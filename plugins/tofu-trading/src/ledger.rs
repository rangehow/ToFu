//! Atomic cash, fee and close accounting for fills admitted by the simulation.

use crate::fees::{FeeBook, Side};
use crate::SimulationError;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
    pub shares: f64,
    pub buy_price: f64,
    pub current_price: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SimulationLedger {
    cash: f64,
    total_fees: f64,
    total_trades: u64,
    winning_trades: u64,
}

impl SimulationLedger {
    pub fn new(initial_capital: f64) -> Result<Self, SimulationError> {
        if !initial_capital.is_finite() || initial_capital < 0.0 {
            return Err(SimulationError::InvalidAmount);
        }
        Ok(Self {
            cash: initial_capital,
            total_fees: 0.0,
            total_trades: 0,
            winning_trades: 0,
        })
    }

    pub fn cash(&self) -> f64 {
        self.cash
    }

    pub fn total_fees(&self) -> f64 {
        self.total_fees
    }

    pub fn closed_trades(&self) -> u64 {
        self.total_trades
    }

    pub fn winning_trades(&self) -> u64 {
        self.winning_trades
    }

    pub(crate) fn valid_checkpoint(&self) -> bool {
        self.cash.is_finite()
            && self.cash >= 0.0
            && self.total_fees.is_finite()
            && self.total_fees >= 0.0
            && self.winning_trades <= self.total_trades
    }

    pub fn buy(
        &mut self,
        fees: &FeeBook,
        symbol: &str,
        gross: f64,
        price: f64,
    ) -> Result<f64, SimulationError> {
        self.settle_buy(fees, symbol, gross, price)
            .map(|(shares, _fee)| shares)
    }

    pub(crate) fn settle_buy(
        &mut self,
        fees: &FeeBook,
        symbol: &str,
        gross: f64,
        price: f64,
    ) -> Result<(f64, f64), SimulationError> {
        valid_price(price)?;
        if !gross.is_finite() || gross <= 0.0 {
            return Err(SimulationError::InvalidAmount);
        }
        if gross > self.cash {
            return Err(SimulationError::InsufficientCash);
        }
        let fee = fees.fee_for(symbol, gross, Side::Buy, 0)?;
        let shares = fee.net_amount / price;
        let total_fees = self.total_fees + fee.fee_amount;
        valid_price(shares)?;
        if !total_fees.is_finite() {
            return Err(SimulationError::InvalidAmount);
        }
        self.cash -= gross;
        self.total_fees = total_fees;
        Ok((shares, fee.fee_amount))
    }

    pub fn sell(
        &mut self,
        fees: &FeeBook,
        symbol: &str,
        position: Position,
        price: f64,
        holding_days: u32,
    ) -> Result<f64, SimulationError> {
        self.settle_sell(fees, symbol, position, price, holding_days)
            .map(|(pnl, _fee)| pnl)
    }

    pub(crate) fn settle_sell(
        &mut self,
        fees: &FeeBook,
        symbol: &str,
        position: Position,
        price: f64,
        holding_days: u32,
    ) -> Result<(f64, f64), SimulationError> {
        self.settle_sell_inner(fees, symbol, position, price, holding_days, false)
    }

    /// Settle a replay/liquidation exit where minimum-commission shortfalls
    /// cannot make proceeds negative or abort closing a crashed position.
    pub(crate) fn settle_exit(
        &mut self,
        fees: &FeeBook,
        symbol: &str,
        position: Position,
        price: f64,
        holding_days: u32,
    ) -> Result<(f64, f64), SimulationError> {
        self.settle_sell_inner(fees, symbol, position, price, holding_days, true)
    }

    fn settle_sell_inner(
        &mut self,
        fees: &FeeBook,
        symbol: &str,
        position: Position,
        price: f64,
        holding_days: u32,
        cap_to_proceeds: bool,
    ) -> Result<(f64, f64), SimulationError> {
        valid_price(position.buy_price)?;
        valid_price(position.shares)?;
        valid_price(price)?;
        let gross = price * position.shares;
        let mut fee = fees.fee_for(symbol, gross, Side::Sell, holding_days)?;
        if cap_to_proceeds {
            fee = fee.capped_to_proceeds(gross);
        }
        let pnl = (price - position.buy_price) / position.buy_price * 100.0;
        let cash = self.cash + fee.net_amount;
        let total_fees = self.total_fees + fee.fee_amount;
        let trades = self
            .total_trades
            .checked_add(1)
            .ok_or(SimulationError::InvalidAmount)?;
        if !cash.is_finite() || !total_fees.is_finite() || !pnl.is_finite() {
            return Err(SimulationError::InvalidAmount);
        }
        if cash < 0.0 {
            return Err(SimulationError::InsufficientCash);
        }
        self.cash = cash;
        self.total_fees = total_fees;
        self.total_trades = trades;
        self.winning_trades += u64::from(pnl > 0.0);
        Ok((pnl, fee.fee_amount))
    }

    pub fn value<'a>(
        &self,
        positions: impl IntoIterator<Item = &'a Position>,
    ) -> Result<f64, SimulationError> {
        let held = positions.into_iter().try_fold(0.0, |sum, position| {
            let price = position.current_price.unwrap_or(position.buy_price);
            valid_price(price)?;
            valid_price(position.shares)?;
            Ok(sum + price * position.shares)
        })?;
        let value = self.cash + held;
        if !value.is_finite() {
            return Err(SimulationError::InvalidAmount);
        }
        Ok(value)
    }
}

fn valid_price(value: f64) -> Result<(), SimulationError> {
    if !value.is_finite() || value <= 0.0 {
        return Err(SimulationError::InvalidPrice);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-10,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn ledger_construction_and_atomic_buy_sell_accounting() {
        for bad in [-0.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                SimulationLedger::new(bad),
                Err(SimulationError::InvalidAmount)
            );
        }
        let zero = SimulationLedger::new(0.0).expect("zero capital allowed");
        approx(zero.cash(), 0.0);

        let fees = FeeBook::default();
        let mut ledger = SimulationLedger::new(10_000.0).expect("ledger");

        // Overbuy leaves ledger completely unchanged.
        assert_eq!(
            ledger.buy(&fees, "600519", 10_000.01, 100.0),
            Err(SimulationError::InsufficientCash)
        );
        approx(ledger.cash(), 10_000.0);
        approx(ledger.total_fees(), 0.0);

        // Invalid price or non-positive gross rejected atomically.
        for bad_price in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                ledger.buy(&fees, "600519", 1_000.0, bad_price),
                Err(SimulationError::InvalidPrice)
            );
        }
        for bad_gross in [0.0, -100.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                ledger.buy(&fees, "600519", bad_gross, 100.0),
                Err(SimulationError::InvalidAmount)
            );
        }

        // Buy 510300 (ETF): gross 5_000 -> fee = max(1.25, 0.1) = 1.25 -> net = 4_998.75 -> shares = 499.875 at price 10.0.
        let shares = ledger.buy(&fees, "510300", 5_000.0, 10.0).expect("etf buy");
        approx(shares, 499.875);
        approx(ledger.cash(), 5_000.0);
        approx(ledger.total_fees(), 1.25);

        let pos = Position {
            shares,
            buy_price: 10.0,
            current_price: Some(12.0),
        };
        approx(
            ledger.value(std::iter::once(&pos)).expect("mark to market"),
            5_000.0 + 499.875 * 12.0,
        );
        let pos_fallback = Position {
            current_price: None,
            ..pos
        };
        approx(
            ledger
                .value(std::iter::once(&pos_fallback))
                .expect("fallback to buy_price"),
            5_000.0 + 499.875 * 10.0,
        );

        // Winning sell (+20%): increments both closed_trades and winning_trades.
        let pnl_win = ledger
            .sell(&fees, "510300", pos, 12.0, 5)
            .expect("win sell");
        approx(pnl_win, 20.0);
        assert_eq!(ledger.closed_trades(), 1);
        assert_eq!(ledger.winning_trades(), 1);

        // Flat sell (0%): increments closed_trades, NOT winning_trades.
        let flat_pos = Position {
            shares: 10.0,
            buy_price: 10.0,
            current_price: None,
        };
        let pnl_flat = ledger
            .sell(&fees, "510300", flat_pos, 10.0, 1)
            .expect("flat sell");
        approx(pnl_flat, 0.0);
        assert_eq!(ledger.closed_trades(), 2);
        assert_eq!(ledger.winning_trades(), 1);
    }

    #[test]
    fn sell_refuses_short_positions_and_fee_exceeding_cash_atomically() {
        let fees = FeeBook::default();
        let mut ledger = SimulationLedger::new(0.0).expect("zero cash ledger");

        // Zero or negative shares (short/oversell) or invalid prices are rejected.
        for bad_pos in [
            Position {
                shares: 0.0,
                buy_price: 10.0,
                current_price: None,
            },
            Position {
                shares: -5.0,
                buy_price: 10.0,
                current_price: None,
            },
            Position {
                shares: 5.0,
                buy_price: 0.0,
                current_price: None,
            },
        ] {
            assert_eq!(
                ledger.sell(&fees, "600519", bad_pos, 10.0, 1),
                Err(SimulationError::InvalidPrice)
            );
        }

        // Stock sell of gross 1.0 incurs min_commission 5.0 -> net_amount = -4.0 -> pushes zero cash negative -> refused atomically!
        let tiny_pos = Position {
            shares: 1.0,
            buy_price: 1.0,
            current_price: None,
        };
        assert_eq!(
            ledger.sell(&fees, "600519", tiny_pos, 1.0, 1),
            Err(SimulationError::InsufficientCash)
        );
        approx(ledger.cash(), 0.0);
        approx(ledger.total_fees(), 0.0);
        assert_eq!(ledger.closed_trades(), 0);
    }

    #[test]
    fn checkpoint_tamper_detection_rejects_corrupt_invariants_and_unknown_fields() {
        let valid = SimulationLedger::new(1_000.0).expect("valid");
        assert!(valid.valid_checkpoint());

        let tampered_cases = [
            // winning_trades > total_trades
            r#"{"cash":1000.0,"total_fees":0.0,"total_trades":1,"winning_trades":2}"#,
            // negative cash
            r#"{"cash":-1.0,"total_fees":0.0,"total_trades":0,"winning_trades":0}"#,
            // negative total_fees
            r#"{"cash":1000.0,"total_fees":-0.5,"total_trades":0,"winning_trades":0}"#,
        ];
        for raw in tampered_cases {
            let decoded: SimulationLedger = serde_json::from_str(raw).expect("deserialize");
            assert!(
                !decoded.valid_checkpoint(),
                "tampered checkpoint should fail validation: {raw}"
            );
        }

        // Unknown fields rejected by serde(deny_unknown_fields).
        let extra_field =
            r#"{"cash":1000.0,"total_fees":0.0,"total_trades":0,"winning_trades":0,"extra":1}"#;
        let err = serde_json::from_str::<SimulationLedger>(extra_field)
            .expect_err("unknown field must be rejected");
        assert!(err.to_string().contains("unknown field `extra`"));
    }
}
