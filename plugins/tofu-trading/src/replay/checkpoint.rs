//! Durable replay frontier. An authority-owned checkpoint binds the full
//! historical input and restores the next open without re-admitting orders.

use super::{
    Holding, Intent, PendingOrder, Replay, ReplayConfig, ReplayError, StagedDay, State, Trigger,
    HISTORICAL_MINIMUM_ORDER,
};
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
        let next_date = market.next_date(checkpoint.settled_through, replay.config.end_date);
        if (checkpoint.settled_through == replay.config.end_date || next_date.is_none())
            && !checkpoint.pending.is_empty()
        {
            return Err(ReplayError::InvalidCheckpoint);
        }
        if checkpoint.holdings.len() > replay.config.max_positions
            || checkpoint.holdings.iter().any(|(symbol, holding)| {
                if holding.bought_on < replay.config.start_date
                    || holding.bought_on > checkpoint.settled_through
                    || market
                        .quote(symbol, holding.bought_on)
                        .and_then(|bar| bar.open)
                        != Some(holding.buy_price)
                    || !holding.last_mark.is_finite()
                    || holding.last_mark <= 0.0
                    || !holding.shares.is_finite()
                    || holding.shares <= 0.0
                {
                    return true;
                }
                let expected_last_mark = market
                    .closes(symbol, holding.bought_on, checkpoint.settled_through)
                    .last()
                    .unwrap_or(holding.buy_price);
                let expected_holding_bars = if holding.bought_on < checkpoint.settled_through {
                    holding.bought_on.succ_opt().map_or(0usize, |after| {
                        market
                            .closes(symbol, after, checkpoint.settled_through)
                            .count()
                    })
                } else {
                    0
                };
                let expected_holding_bars =
                    u32::try_from(expected_holding_bars).unwrap_or(u32::MAX);
                holding.last_mark != expected_last_mark
                    || holding.holding_bars != expected_holding_bars
            })
        {
            return Err(ReplayError::InvalidCheckpoint);
        }
        let mut unresolved = BTreeSet::new();
        for (fill_date, orders) in &checkpoint.pending {
            if *fill_date <= checkpoint.settled_through
                || *fill_date > replay.config.end_date
                || orders.is_empty()
            {
                return Err(ReplayError::InvalidCheckpoint);
            }
            for order in orders {
                let trigger_valid = match order.trigger {
                    Trigger::Decision => true,
                    Trigger::StopLoss | Trigger::TakeProfit => matches!(order.intent, Intent::Sell),
                    Trigger::FinalLiquidation => false,
                };
                let intent_valid = match order.intent {
                    Intent::Buy { amount } => {
                        amount.is_finite()
                            && amount >= HISTORICAL_MINIMUM_ORDER
                            && !checkpoint.holdings.contains_key(&order.symbol)
                    }
                    Intent::Sell => checkpoint.holdings.contains_key(&order.symbol),
                };
                if !trigger_valid
                    || !intent_valid
                    || order.decided_on < replay.config.start_date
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
        replay.next_date = next_date;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeBook;
    use crate::market::Bar;
    use crate::replay::{Decision, DecisionOutcome, Intent, Trigger};
    use crate::risk::RiskPolicy;
    use std::num::NonZeroUsize;

    fn d(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn sample_market(day2_close: f64) -> MarketHistory {
        MarketHistory::new([
            Bar {
                symbol: "510300".into(),
                date: d(2025, 1, 2),
                open: Some(4.0),
                close: Some(4.1),
            },
            Bar {
                symbol: "510300".into(),
                date: d(2025, 1, 3),
                open: Some(4.2),
                close: Some(day2_close),
            },
            Bar {
                symbol: "510300".into(),
                date: d(2025, 1, 6),
                open: Some(4.4),
                close: Some(4.5),
            },
        ])
        .expect("market")
    }

    fn sample_config() -> ReplayConfig {
        ReplayConfig {
            start_date: d(2025, 1, 2),
            end_date: d(2025, 1, 6),
            initial_capital: 10_000.0,
            max_positions: 2,
            max_position_pct: 50.0,
            min_confidence: 60.0,
            step_days: NonZeroUsize::new(1).expect("non-zero"),
            risk: RiskPolicy::Fixed {
                stop_loss_pct: 10.0,
                take_profit_pct: 25.0,
            },
        }
    }

    fn capture_day1_checkpoint(market: &MarketHistory, config: ReplayConfig) -> ReplayCheckpoint {
        let fees = FeeBook::default();
        let mut replay = Replay::new(market, config).expect("replay");
        let mut staged = replay
            .stage(&fees)
            .expect("stage day 1")
            .expect("day 1 present");
        let outcome = staged.decide(Decision {
            symbol: "510300".into(),
            intent: Intent::Buy { amount: 2_000.0 },
            confidence: 80.0,
            reason: "momentum".into(),
        });
        assert_eq!(outcome, DecisionOutcome::Queued);
        let checkpoint = staged.checkpoint().expect("checkpoint");
        staged.commit();
        checkpoint
    }

    #[test]
    fn resume_refuses_market_and_config_input_identity_drift() {
        let market = sample_market(4.3);
        let config = sample_config();
        let checkpoint = capture_day1_checkpoint(&market, config.clone());
        let encoded = serde_json::to_string(&checkpoint).expect("serialize checkpoint");

        // Unchanged inputs resume cleanly at day 2.
        let decoded: ReplayCheckpoint = serde_json::from_str(&encoded).expect("deserialize");
        let resumed = Replay::resume(&market, config.clone(), decoded).expect("clean resume");
        assert_eq!(resumed.next_trading_date(), Some(d(2025, 1, 3)));

        // Market bar price drift is rejected.
        let drifted_market = sample_market(4.31);
        let cp_for_market: ReplayCheckpoint = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(
            Replay::resume(&drifted_market, config.clone(), cp_for_market).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // Config capital drift is rejected.
        let mut drifted_capital = config.clone();
        drifted_capital.initial_capital = 10_001.0;
        let cp_for_cap: ReplayCheckpoint = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(
            Replay::resume(&market, drifted_capital, cp_for_cap).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // Config risk-policy drift is rejected.
        let mut drifted_risk = config;
        drifted_risk.risk = RiskPolicy::Fixed {
            stop_loss_pct: 12.0,
            take_profit_pct: 25.0,
        };
        let cp_for_risk: ReplayCheckpoint = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(
            Replay::resume(&market, drifted_risk, cp_for_risk).err(),
            Some(ReplayError::InvalidCheckpoint)
        );
    }

    #[test]
    fn resume_refuses_tampered_version_holdings_and_pending_orders() {
        let market = sample_market(4.3);
        let config = sample_config();
        let base = capture_day1_checkpoint(&market, config.clone());
        let encoded = serde_json::to_string(&base).expect("serialize");

        // 1. Wrong checkpoint version.
        let mut bad_version: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        bad_version.version = CHECKPOINT_VERSION + 1;
        assert_eq!(
            Replay::resume(&market, config.clone(), bad_version).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 2. Settled date not in trading calendar.
        let mut bad_date: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        bad_date.settled_through = d(2025, 1, 4);
        assert_eq!(
            Replay::resume(&market, config.clone(), bad_date).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 3. Forged holding whose buy_price does not match market open on bought_on.
        let mut bad_holding: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        bad_holding.holdings.insert(
            "510300".into(),
            Holding {
                shares: 100.0,
                buy_price: 9.99,
                bought_on: d(2025, 1, 2),
                last_mark: 4.1,
                holding_bars: 1,
            },
        );
        assert_eq!(
            Replay::resume(&market, config.clone(), bad_holding).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 4. Pending order targeting a fill_date <= settled_through.
        let mut bad_pending_date: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        bad_pending_date.pending.insert(
            d(2025, 1, 2),
            vec![PendingOrder {
                decided_on: d(2025, 1, 2),
                symbol: "510300".into(),
                intent: Intent::Sell,
                trigger: Trigger::Decision,
                reason: "forged".into(),
            }],
        );
        assert_eq!(
            Replay::resume(&market, config.clone(), bad_pending_date).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 5. Duplicate unresolved symbol in pending queue.
        let mut dup_pending: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        dup_pending
            .pending
            .get_mut(&d(2025, 1, 3))
            .expect("pending on day 2")
            .push(PendingOrder {
                decided_on: d(2025, 1, 2),
                symbol: "510300".into(),
                intent: Intent::Buy { amount: 500.0 },
                trigger: Trigger::Decision,
                reason: "dup".into(),
            });
        assert_eq!(
            Replay::resume(&market, config.clone(), dup_pending).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 6. Pending buy with invalid amount (< HISTORICAL_MINIMUM_ORDER or non-finite).
        for bad_amount in [50.0, 0.0, -100.0, f64::NAN, f64::INFINITY] {
            let mut bad_buy: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
            bad_buy.pending.get_mut(&d(2025, 1, 3)).unwrap()[0].intent =
                Intent::Buy { amount: bad_amount };
            assert_eq!(
                Replay::resume(&market, config.clone(), bad_buy).err(),
                Some(ReplayError::InvalidCheckpoint)
            );
        }

        // 7. Pending sell for symbol not present in holdings.
        let mut phantom_sell: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        phantom_sell.pending.get_mut(&d(2025, 1, 3)).unwrap()[0].intent = Intent::Sell;
        assert_eq!(
            Replay::resume(&market, config.clone(), phantom_sell).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 8. Pending buy for symbol already in holdings.
        let mut already_held_buy: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        already_held_buy.holdings.insert(
            "510300".into(),
            Holding {
                shares: 100.0,
                buy_price: 4.0,
                bought_on: d(2025, 1, 2),
                last_mark: 4.1,
                holding_bars: 0,
            },
        );
        assert_eq!(
            Replay::resume(&market, config.clone(), already_held_buy).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 9. Trigger::FinalLiquidation in pending is rejected.
        let mut final_liq_pending: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        final_liq_pending.pending.get_mut(&d(2025, 1, 3)).unwrap()[0].trigger =
            Trigger::FinalLiquidation;
        assert_eq!(
            Replay::resume(&market, config.clone(), final_liq_pending).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 10. Risk triggers (StopLoss/TakeProfit) on Buy intent in pending are rejected.
        let mut stop_buy_pending: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        stop_buy_pending.pending.get_mut(&d(2025, 1, 3)).unwrap()[0].trigger = Trigger::StopLoss;
        assert_eq!(
            Replay::resume(&market, config.clone(), stop_buy_pending).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 11. Non-empty pending when settled_through == end_date is rejected.
        let mut end_day_pending: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        end_day_pending.settled_through = d(2025, 1, 6);
        end_day_pending.pending.clear();
        end_day_pending.pending.insert(
            d(2025, 1, 7),
            vec![PendingOrder {
                decided_on: d(2025, 1, 6),
                symbol: "510300".into(),
                intent: Intent::Buy { amount: 500.0 },
                trigger: Trigger::Decision,
                reason: "after end".into(),
            }],
        );
        assert_eq!(
            Replay::resume(&market, config.clone(), end_day_pending).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        // 12. Forged holding_bars (e.g. u32::MAX) and forged last_mark are rejected.
        let mut forged_bars: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        forged_bars.pending.clear();
        forged_bars.holdings.insert(
            "510300".into(),
            Holding {
                shares: 100.0,
                buy_price: 4.0,
                bought_on: d(2025, 1, 2),
                last_mark: 4.1,
                holding_bars: u32::MAX,
            },
        );
        assert_eq!(
            Replay::resume(&market, config.clone(), forged_bars).err(),
            Some(ReplayError::InvalidCheckpoint)
        );

        let mut forged_mark: ReplayCheckpoint = serde_json::from_str(&encoded).unwrap();
        forged_mark.pending.clear();
        forged_mark.holdings.insert(
            "510300".into(),
            Holding {
                shares: 100.0,
                buy_price: 4.0,
                bought_on: d(2025, 1, 2),
                last_mark: 999.0,
                holding_bars: 0,
            },
        );
        assert_eq!(
            Replay::resume(&market, config, forged_mark).err(),
            Some(ReplayError::InvalidCheckpoint)
        );
    }
}
