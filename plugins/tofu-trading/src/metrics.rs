//! Shared equity arithmetic. Reports own annualization and variance policy.

use crate::SimulationError;

pub use tofu_contracts::trading_equity::Drawdown;

pub fn adjacent_returns(equity: &[f64]) -> Result<Vec<f64>, SimulationError> {
    finite(equity)?;
    let returns: Vec<_> = equity
        .windows(2)
        .map(|pair| {
            let [previous, current] = [pair[0], pair[1]];
            if previous > 0.0 {
                (current - previous) / previous
            } else {
                0.0
            }
        })
        .collect();
    finite(&returns)?;
    Ok(returns)
}

pub fn sample_return_statistics(returns: &[f64]) -> Result<(f64, f64), SimulationError> {
    finite(returns)?;
    if returns.is_empty() {
        return Err(SimulationError::InvalidEquityHistory);
    }
    let mean = returns.iter().sum::<f64>() / returns.len() as f64;
    let denominator = returns.len().saturating_sub(1).max(1) as f64;
    let deviation = (returns
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / denominator)
        .sqrt();
    finite(&[mean, deviation])?;
    Ok((mean, deviation))
}

pub fn maximum_drawdown<'a>(
    equity: &[f64],
    dates: &'a [&str],
) -> Result<Drawdown<'a>, SimulationError> {
    tofu_contracts::trading_equity::maximum_drawdown(equity, dates)
        .map_err(|_| SimulationError::InvalidEquityHistory)
}

fn finite(values: &[f64]) -> Result<(), SimulationError> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(SimulationError::InvalidEquityHistory);
    }
    Ok(())
}
