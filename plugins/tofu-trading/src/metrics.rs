//! Shared equity arithmetic. Reports own annualization and variance policy.

use crate::SimulationError;

pub use tofu_contracts::trading_equity::Drawdown;

pub fn adjacent_returns(equity: &[f64]) -> Result<Vec<f64>, SimulationError> {
    tofu_contracts::trading_equity::adjacent_returns(equity)
        .map_err(|_| SimulationError::InvalidEquityHistory)
}

pub fn sample_return_statistics(returns: &[f64]) -> Result<(f64, f64), SimulationError> {
    tofu_contracts::trading_equity::sample_return_statistics(returns)
        .map_err(|_| SimulationError::InvalidEquityHistory)
}

pub fn maximum_drawdown<'a>(
    equity: &[f64],
    dates: &'a [&str],
) -> Result<Drawdown<'a>, SimulationError> {
    tofu_contracts::trading_equity::maximum_drawdown(equity, dates)
        .map_err(|_| SimulationError::InvalidEquityHistory)
}
