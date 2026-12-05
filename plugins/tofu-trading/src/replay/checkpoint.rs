//! Durable replay frontier. An authority-owned checkpoint binds the full
//! historical input and restores the next open without re-admitting orders.

use super::{Holding, PendingOrder, Replay, ReplayConfig, ReplayError, StagedDay, State};
use crate::ledger::SimulationLedger;
use crate::market::MarketHistory;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const CHECKPOINT_VERSION: u16 = 1;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayCheckpoint {
    version: u16,
    input_digest: [u8; 32],
    settled_through: NaiveDate,
    ledger: SimulationLedger,
    holdings: BTreeMap<String, Holding>,
    pending: BTreeMap<NaiveDate, Vec<PendingOrder>>,
}

impl<'market> Replay<'market> {
    pub(crate) fn input_identity(&self) -> Result<[u8; 32], ReplayError> {
        input_digest(self.market, &self.config)
    }

    pub(crate) fn restore(&mut self, checkpoint: ReplayCheckpoint) -> Result<(), ReplayError> {
        *self = Self::resume(self.market, self.config.clone(), checkpoint)?;
        Ok(())
    }

    /// Restore a previously accepted checkpoint read from the owner's store.
    pub fn resume(
        market: &'market MarketHistory,
        config: ReplayConfig,
        checkpoint: ReplayCheckpoint,
    ) -> Result<Self, ReplayError> {
        let mut replay = Self::new(market, config)?;
        if checkpoint.version != CHECKPOINT_VERSION
            || checkpoint.input_digest != input_digest(market, &replay.config)?
            || !checkpoint.ledger.valid_checkpoint()
            || checkpoint.settled_through > replay.config.end_date
        {
            return Err(ReplayError::InvalidCheckpoint);
        }
        let completed_days = market
            .days_through(replay.config.start_date, checkpoint.settled_through)
            .ok_or(ReplayError::InvalidCheckpoint)?;
        if checkpoint.holdings.len() > replay.config.max_positions
            || checkpoint.holdings.iter().any(|(symbol, holding)| {
                holding.bought_on < replay.config.start_date
                    || holding.bought_on > checkpoint.settled_through
                    || market
                        .quote(symbol, holding.bought_on)
                        .and_then(|bar| bar.open)
                        != Some(holding.buy_price)
                    || !holding.last_mark.is_finite()
                    || holding.last_mark <= 0.0
                    || !holding.shares.is_finite()
                    || holding.shares <= 0.0
            })
        {
            return Err(ReplayError::InvalidCheckpoint);
        }
        let mut unresolved = BTreeSet::new();
        for (fill_date, orders) in &checkpoint.pending {
            if *fill_date <= checkpoint.settled_through || orders.is_empty() {
                return Err(ReplayError::InvalidCheckpoint);
            }
            for order in orders {
                if order.decided_on < replay.config.start_date
                    || order.decided_on > checkpoint.settled_through
                    || market.next_bar_date(&order.symbol, order.decided_on, replay.config.end_date)
                        != Some(*fill_date)
                    || !unresolved.insert(order.symbol.clone())
                {
                    return Err(ReplayError::InvalidCheckpoint);
                }
            }
        }
        replay.state = State {
            ledger: checkpoint.ledger,
            holdings: checkpoint.holdings,
            pending: checkpoint.pending,
            unresolved,
        };
        replay.day_index = completed_days;
        replay.next_date = market.next_date(checkpoint.settled_through, replay.config.end_date);
        Ok(replay)
    }
}

impl StagedDay<'_, '_> {
    pub(crate) fn is_final(&self) -> bool {
        self.next_date.is_none()
    }

    /// Freeze the staged frontier before its durable records commit.
    pub fn checkpoint(&self) -> Result<ReplayCheckpoint, ReplayError> {
        Ok(ReplayCheckpoint {
            version: CHECKPOINT_VERSION,
            input_digest: input_digest(self.replay.market, &self.replay.config)?,
            settled_through: self.report.date,
            ledger: self.state.ledger.clone(),
            holdings: self.state.holdings.clone(),
            pending: self.state.pending.clone(),
        })
    }
}

fn input_digest(market: &MarketHistory, config: &ReplayConfig) -> Result<[u8; 32], ReplayError> {
    let mut digest = Sha256::new();
    digest.update(b"tofu.trading.replay-input/v1\0");
    digest.update(market.digest());
    digest.update(serde_json::to_vec(config).map_err(|_| ReplayError::InvalidConfig)?);
    Ok(digest.finalize().into())
}
