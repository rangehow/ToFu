//! Shared equity arithmetic. Reports own annualization and variance policy.

use crate::SimulationError;

#[derive(Debug, PartialEq)]
pub struct Drawdown<'a> {
    pub fraction: f64,
    pub peak_date: &'a str,
    pub trough_date: &'a str,
    pub periods_to_trough: usize,
}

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
    finite(equity)?;
    if equity.is_empty() || equity.len() != dates.len() {
        return Err(SimulationError::InvalidEquityHistory);
    }
    let mut peak = equity[0];
    let (mut peak_index, mut worst_peak_index, mut trough_index) = (0, 0, 0);
    let mut worst = 0.0;
    for (index, value) in equity.iter().copied().enumerate() {
        if value > peak {
            peak = value;
            peak_index = index;
        }
        if peak > 0.0 {
            let decline = (peak - value) / peak;
            if decline > worst {
                worst = decline;
                worst_peak_index = peak_index;
                trough_index = index;
            }
        }
    }
    finite(&[worst])?;
    Ok(Drawdown {
        fraction: worst,
        peak_date: dates[worst_peak_index],
        trough_date: dates[trough_index],
        periods_to_trough: trough_index - worst_peak_index,
    })
}

fn finite(values: &[f64]) -> Result<(), SimulationError> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(SimulationError::InvalidEquityHistory);
    }
    Ok(())
}
