//! Durable owner-scoped replay sessions. One storage transaction advances the
//! checkpoint and writes the completed trading day's immutable receipt.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fmt;
use uuid::Uuid;

use crate::fees::FeeBook;
use crate::market::MarketHistory;
use crate::replay::{DaySettlement, Decision, Replay, ReplayCheckpoint, ReplayConfig, ReplayError};
use crate::storage::{RepositoryError, RowWrite, StoredRow, TradingRepository};

const RUN_TABLE: &str = "trading_replay_runs";
const STEP_TABLE: &str = "trading_replay_steps";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Complete,
    Cancelled,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RunRecord {
    input: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scenario: Option<[u8; 32]>,
    status: Status,
    // Keep the checkpoint bytes opaque to transports that normalize JSON
    // numbers with a different floating-point parser.
    checkpoint: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StepReceipt {
    pub request_id: String,
    pub date: NaiveDate,
    pub status: Status,
    pub report: Value,
}

#[derive(Debug)]
pub enum SessionError {
    Storage(RepositoryError),
    Replay(ReplayError),
    InvalidRecord,
    ChangedInputs,
    Stale,
    Terminal(Status),
    DecisionSource(String),
}

impl From<ReplayError> for SessionError {
    fn from(error: ReplayError) -> Self {
        Self::Replay(error)
    }
}

impl From<RepositoryError> for SessionError {
    fn from(error: RepositoryError) -> Self {
        Self::Storage(error)
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => error.fmt(output),
            Self::Replay(error) => error.fmt(output),
            Self::InvalidRecord => write!(output, "Malformed retained trading replay record"),
            Self::ChangedInputs => write!(output, "Historical replay inputs changed"),
            Self::Stale => write!(output, "Historical replay has advanced in the owner store"),
            Self::Terminal(status) => write!(output, "Historical replay is {status:?}"),
            Self::DecisionSource(error) => {
                write!(output, "Historical decision source failed: {error}")
            }
        }
    }
}

impl std::error::Error for SessionError {}

pub struct ReplaySession<'store, 'market> {
    repository: &'store TradingRepository,
    replay: Replay<'market>,
    run_id: Uuid,
    version: u64,
    input: [u8; 32],
    scenario: Option<[u8; 32]>,
    status: Status,
}

impl<'store, 'market> ReplaySession<'store, 'market> {
    pub fn open(
        repository: &'store TradingRepository,
        run_id: Uuid,
        market: &'market MarketHistory,
        config: ReplayConfig,
    ) -> Result<Self, SessionError> {
        Self::open_bound(repository, run_id, market, config, None)
    }

    pub fn open_scenario(
        repository: &'store TradingRepository,
        run_id: Uuid,
        market: &'market MarketHistory,
        config: ReplayConfig,
        scenario: [u8; 32],
    ) -> Result<Self, SessionError> {
        Self::open_bound(repository, run_id, market, config, Some(scenario))
    }

    fn open_bound(
        repository: &'store TradingRepository,
        run_id: Uuid,
        market: &'market MarketHistory,
        config: ReplayConfig,
        scenario: Option<[u8; 32]>,
    ) -> Result<Self, SessionError> {
        let replay = Replay::new(market, config.clone())?;
        let input = replay.input_identity()?;
        let key = [json!(run_id.to_string())];
        let row = match repository.get(RUN_TABLE, &key)? {
            Some(row) => row,
            None => {
                let record = RunRecord {
                    input,
                    scenario,
                    status: Status::Running,
                    checkpoint: None,
                };
                let data = run_row(run_id, &record)?;
                match repository.put(RUN_TABLE, &data, 0) {
                    Ok(row) => row,
                    Err(error) => repository.get(RUN_TABLE, &key)?.ok_or(error)?,
                }
            }
        };
        let record = read_record(&row)?;
        if record.input != input || record.scenario != scenario {
            return Err(SessionError::ChangedInputs);
        }
        let replay = match record.checkpoint {
            Some(checkpoint) => Replay::resume(market, config, parse_checkpoint(&checkpoint)?)?,
            None => replay,
        };
        if (record.status == Status::Complete) != replay.next_trading_date().is_none() {
            return Err(SessionError::InvalidRecord);
        }
        Ok(Self {
            repository,
            replay,
            run_id,
            version: row.version,
            input,
            scenario,
            status: record.status,
        })
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn next_trading_date(&self) -> Option<NaiveDate> {
        (self.status == Status::Running)
            .then(|| self.replay.next_trading_date())
            .flatten()
    }

    pub fn read_step(&self, date: NaiveDate) -> Result<Option<StepReceipt>, SessionError> {
        read_replay_day(self.repository, self.run_id, date)
    }

    pub fn settle_day(
        &mut self,
        date: NaiveDate,
        request_id: Uuid,
        fees: &FeeBook,
        decide: impl FnOnce(&DaySettlement) -> Result<Vec<Decision>, SessionError>,
    ) -> Result<StepReceipt, SessionError> {
        let request_id = request_id.to_string();
        if let Some(receipt) = self.read_step(date)? {
            if receipt.request_id != request_id {
                return Err(SessionError::Stale);
            }
            self.refresh()?;
            return Ok(receipt);
        }
        self.check_current()?;
        if self.replay.next_trading_date() != Some(date) {
            return Err(SessionError::Stale);
        }
        let mut staged = self
            .replay
            .stage(fees)?
            .ok_or(SessionError::InvalidRecord)?;
        if staged.view().is_decision_day {
            for decision in decide(staged.view())? {
                staged.decide(decision);
            }
        }
        let status = if staged.is_final() {
            staged.liquidate(fees)?;
            Status::Complete
        } else {
            Status::Running
        };
        let receipt = StepReceipt {
            request_id,
            date,
            status,
            report: serde_json::to_value(staged.view()).map_err(|_| SessionError::InvalidRecord)?,
        };
        let expected_record = RunRecord {
            input: self.input,
            scenario: self.scenario,
            status,
            checkpoint: Some(
                serde_json::to_string(&staged.checkpoint()?)
                    .map_err(|_| SessionError::InvalidRecord)?,
            ),
        };
        let header = run_row(self.run_id, &expected_record)?;
        let step = step_row(self.run_id, &receipt)?;
        let mut version = self
            .version
            .checked_add(1)
            .ok_or(SessionError::InvalidRecord)?;
        let writes = [
            RowWrite {
                table: RUN_TABLE,
                data: &header,
                expected_version: self.version,
            },
            RowWrite {
                table: STEP_TABLE,
                data: &step,
                expected_version: 0,
            },
        ];
        let final_receipt = match self.repository.put_batch(writes) {
            Ok(_) => receipt,
            Err(error) => {
                let stored = self
                    .repository
                    .get(RUN_TABLE, &[json!(self.run_id.to_string())])?;
                let accepted = read_replay_day(self.repository, self.run_id, date)?;
                match (stored, accepted) {
                    (Some(row), Some(accepted))
                        if matches_committed_step(&row, &expected_record, &accepted, &receipt) =>
                    {
                        version = row.version;
                        accepted
                    }
                    _ => return Err(error.into()),
                }
            }
        };
        staged.commit();
        self.version = version;
        self.status = status;
        Ok(final_receipt)
    }

    pub fn cancel(&mut self) -> Result<(), SessionError> {
        if self.status == Status::Cancelled {
            return Ok(());
        }
        let row = self.check_current()?;
        let row = cancel_replay_row(self.repository, self.run_id, row)?;
        self.version = row.version;
        self.status = Status::Cancelled;
        Ok(())
    }

    fn refresh(&mut self) -> Result<(), SessionError> {
        let row = self
            .repository
            .get(RUN_TABLE, &[json!(self.run_id.to_string())])?
            .ok_or(SessionError::InvalidRecord)?;
        let record = read_record(&row)?;
        if row.version < self.version
            || record.input != self.input
            || record.scenario != self.scenario
        {
            return Err(SessionError::InvalidRecord);
        }
        let checkpoint = record.checkpoint.ok_or(SessionError::InvalidRecord)?;
        self.replay.restore(parse_checkpoint(&checkpoint)?)?;
        if (record.status == Status::Complete) != self.replay.next_trading_date().is_none() {
            return Err(SessionError::InvalidRecord);
        }
        self.version = row.version;
        self.status = record.status;
        Ok(())
    }

    fn check_current(&self) -> Result<StoredRow, SessionError> {
        if self.status != Status::Running {
            return Err(SessionError::Terminal(self.status));
        }
        let row = self
            .repository
            .get(RUN_TABLE, &[json!(self.run_id.to_string())])?
            .filter(|row| row.version == self.version)
            .ok_or(SessionError::Stale)?;
        Ok(row)
    }
}

/// Cancel the current owner-bound run without reopening its market or decisions.
/// An already accepted day remains readable. A concurrent settlement can only
/// advance this request to its newer checkpoint or finish the run first.
pub fn cancel_replay(
    repository: &TradingRepository,
    run_id: Uuid,
) -> Result<Option<Status>, SessionError> {
    let key = [json!(run_id.to_string())];
    let Some(mut row) = repository.get(RUN_TABLE, &key)? else {
        return Ok(None);
    };
    loop {
        let version = row.version;
        match cancel_replay_row(repository, run_id, row) {
            Ok(_) => return Ok(Some(Status::Cancelled)),
            Err(SessionError::Storage(RepositoryError::Storage(error)))
                if error.code == "database_conflict" =>
            {
                // Reapply the target state only across a proven committed advancement.
                row = repository
                    .get(RUN_TABLE, &key)?
                    .filter(|row| row.version > version)
                    .ok_or(RepositoryError::Storage(error))?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn cancel_replay_row(
    repository: &TradingRepository,
    run_id: Uuid,
    row: StoredRow,
) -> Result<StoredRow, SessionError> {
    let mut record = read_record(&row)?;
    match record.status {
        Status::Cancelled => return Ok(row),
        Status::Complete => return Err(SessionError::Terminal(Status::Complete)),
        Status::Running => {}
    }
    record.status = Status::Cancelled;
    let data = run_row(run_id, &record)?;
    match repository.put(RUN_TABLE, &data, row.version) {
        Ok(row) => Ok(row),
        Err(error) => Ok(repository
            .get(RUN_TABLE, &[json!(run_id.to_string())])?
            .filter(|row| read_record(row).ok().as_ref() == Some(&record))
            .ok_or(error)?),
    }
}

pub fn read_replay_status(
    repository: &TradingRepository,
    run_id: Uuid,
) -> Result<Option<Status>, SessionError> {
    repository
        .get(RUN_TABLE, &[json!(run_id.to_string())])?
        .as_ref()
        .map(|row| read_record(row).map(|record| record.status))
        .transpose()
}

pub fn read_replay_day(
    repository: &TradingRepository,
    run_id: Uuid,
    date: NaiveDate,
) -> Result<Option<StepReceipt>, SessionError> {
    let key = [json!(run_id.to_string()), json!(date)];
    let Some(row) = repository.get(STEP_TABLE, &key)? else {
        return Ok(None);
    };
    let receipt: StepReceipt = serde_json::from_str(
        row.data
            .get("receipt")
            .and_then(Value::as_str)
            .ok_or(SessionError::InvalidRecord)?,
    )
    .map_err(|_| SessionError::InvalidRecord)?;
    if receipt.date != date
        || receipt.report["date"] != json!(date)
        || receipt.status == Status::Cancelled
        || Uuid::parse_str(&receipt.request_id).is_err()
    {
        return Err(SessionError::InvalidRecord);
    }
    Ok(Some(receipt))
}

fn read_record(row: &StoredRow) -> Result<RunRecord, SessionError> {
    serde_json::from_value(
        row.data
            .get("state")
            .cloned()
            .ok_or(SessionError::InvalidRecord)?,
    )
    .map_err(|_| SessionError::InvalidRecord)
}

fn parse_checkpoint(checkpoint: &str) -> Result<ReplayCheckpoint, SessionError> {
    serde_json::from_str(checkpoint).map_err(|_| SessionError::InvalidRecord)
}

fn run_row(run_id: Uuid, record: &RunRecord) -> Result<Map<String, Value>, SessionError> {
    Ok(Map::from_iter([
        ("run_id".into(), json!(run_id.to_string())),
        (
            "state".into(),
            serde_json::to_value(record).map_err(|_| SessionError::InvalidRecord)?,
        ),
    ]))
}

fn matches_committed_step(
    row: &StoredRow,
    expected_record: &RunRecord,
    accepted: &StepReceipt,
    expected_receipt: &StepReceipt,
) -> bool {
    read_record(row).ok().as_ref() == Some(expected_record)
        && accepted.request_id == expected_receipt.request_id
        && accepted.date == expected_receipt.date
        && accepted.status == expected_receipt.status
}

fn step_row(run_id: Uuid, receipt: &StepReceipt) -> Result<Map<String, Value>, SessionError> {
    Ok(Map::from_iter([
        ("run_id".into(), json!(run_id.to_string())),
        ("date".into(), json!(receipt.date)),
        (
            "receipt".into(),
            json!(serde_json::to_string(receipt).map_err(|_| SessionError::InvalidRecord)?),
        ),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2025, 1, 2).expect("valid date")
    }

    #[test]
    fn lost_ack_recovery_matches_typed_fields_despite_json_float_normalization() {
        let run_id = Uuid::from_u128(99);
        let req_id = Uuid::from_u128(100).to_string();
        let expected_record = RunRecord {
            input: [7u8; 32],
            scenario: None,
            status: Status::Running,
            checkpoint: Some("{\"version\":1}".into()),
        };
        let stored_row = StoredRow {
            key: "row|trading_replay_runs|k".into(),
            version: 2,
            data: run_row(run_id, &expected_record).expect("run_row"),
        };
        let expected_receipt = StepReceipt {
            request_id: req_id.clone(),
            date: sample_date(),
            status: Status::Running,
            report: json!({"date": "2025-01-02", "cash": 1000.0, "equity": 1000.0}),
        };
        // Transport normalized `1000.0` to integer `1000`: raw `Value` equality would fail!
        let normalized_accepted = StepReceipt {
            request_id: req_id.clone(),
            date: sample_date(),
            status: Status::Running,
            report: json!({"date": "2025-01-02", "cash": 1000, "equity": 1000}),
        };
        assert_ne!(normalized_accepted, expected_receipt);
        assert!(matches_committed_step(
            &stored_row,
            &expected_record,
            &normalized_accepted,
            &expected_receipt
        ));

        // Mismatched request_id, date, status, or checkpoint must fail recovery.
        let wrong_req = StepReceipt {
            request_id: Uuid::from_u128(101).to_string(),
            ..normalized_accepted
        };
        assert!(!matches_committed_step(
            &stored_row,
            &expected_record,
            &wrong_req,
            &expected_receipt
        ));

        let wrong_status = StepReceipt {
            request_id: req_id,
            date: sample_date(),
            status: Status::Complete,
            report: json!({"date": "2025-01-02", "cash": 1000}),
        };
        assert!(!matches_committed_step(
            &stored_row,
            &expected_record,
            &wrong_status,
            &expected_receipt
        ));

        let mut wrong_checkpoint = RunRecord {
            input: [7u8; 32],
            scenario: None,
            status: Status::Running,
            checkpoint: Some("{\"version\":1,\"other\":true}".into()),
        };
        let wrong_row = StoredRow {
            key: stored_row.key.clone(),
            version: 2,
            data: run_row(run_id, &wrong_checkpoint).expect("run_row"),
        };
        assert!(!matches_committed_step(
            &wrong_row,
            &expected_record,
            &expected_receipt,
            &expected_receipt
        ));
        wrong_checkpoint.checkpoint = expected_record.checkpoint.clone();
        assert_eq!(wrong_checkpoint, expected_record);
    }
}
