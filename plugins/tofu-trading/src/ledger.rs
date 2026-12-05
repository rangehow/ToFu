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
        valid_price(position.buy_price)?;
        valid_price(position.shares)?;
        valid_price(price)?;
        let fee = fees.fee_for(symbol, price * position.shares, Side::Sell, holding_days)?;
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
