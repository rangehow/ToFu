//! Equity arithmetic shared by the native backtest plugin and replay API.

#[derive(Debug, PartialEq)]
pub struct InvalidEquityHistory;

#[derive(Debug, PartialEq)]
pub struct Drawdown<'a> {
    pub fraction: f64,
    pub peak_date: &'a str,
    pub trough_date: &'a str,
    pub periods_to_trough: usize,
}

pub fn maximum_drawdown<'a>(
    equity: &[f64],
    dates: &'a [&str],
) -> Result<Drawdown<'a>, InvalidEquityHistory> {
    if equity.is_empty()
        || equity.len() != dates.len()
        || equity.iter().any(|point| !point.is_finite())
    {
        return Err(InvalidEquityHistory);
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
    if !worst.is_finite() {
        return Err(InvalidEquityHistory);
    }
    Ok(Drawdown {
        fraction: worst,
        peak_date: dates[worst_peak_index],
        trough_date: dates[trough_index],
        periods_to_trough: trough_index - worst_peak_index,
    })
}

pub fn adjacent_returns(equity: &[f64]) -> Result<Vec<f64>, InvalidEquityHistory> {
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

pub fn sample_return_statistics(returns: &[f64]) -> Result<(f64, f64), InvalidEquityHistory> {
    finite(returns)?;
    if returns.is_empty() {
        return Err(InvalidEquityHistory);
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

fn finite(values: &[f64]) -> Result<(), InvalidEquityHistory> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(InvalidEquityHistory);
    }
    Ok(())
}

/// Sample-policy backtest ratios over retained daily observations.
pub struct BacktestRisk {
    pub annualized_return_pct: Option<f64>,
    pub annualized_volatility_pct: f64,
    pub sharpe_ratio: f64,
    pub sortino_ratio: f64,
    pub calmar_ratio: Option<f64>,
    pub profit_factor: Option<f64>,
}

pub fn backtest_risk(
    equity: &[f64],
    drawdown_fraction: f64,
) -> Result<BacktestRisk, InvalidEquityHistory> {
    // The retired backtest's daily-observation and CNY reference conventions.
    const OBSERVATIONS_PER_YEAR: f64 = 252.0;
    const ANNUAL_RISK_FREE_RETURN: f64 = 0.025;
    let first = *equity.first().ok_or(InvalidEquityHistory)?;
    let last = *equity.last().ok_or(InvalidEquityHistory)?;
    let daily = adjacent_returns(equity)?;
    let (mean, deviation) = if daily.is_empty() {
        (0.0, 0.0)
    } else {
        sample_return_statistics(&daily)?
    };

    let annualized_return = if first > 0.0 && last > 0.0 {
        ((last / first).powf(OBSERVATIONS_PER_YEAR / equity.len() as f64) - 1.0) * 100.0
    } else {
        0.0
    };
    let annualization = OBSERVATIONS_PER_YEAR.sqrt();
    let reference = ANNUAL_RISK_FREE_RETURN / OBSERVATIONS_PER_YEAR;
    let excess = (mean - reference) * annualization;
    let (mut downside_count, mut downside_sum) = (0usize, 0.0);
    let (mut gains, mut losses) = (0.0, 0.0);
    for value in daily {
        if value < reference {
            downside_count += 1;
            downside_sum += (value - reference).powi(2);
        }
        gains += value.max(0.0);
        losses += (-value).max(0.0);
    }
    let downside = (downside_sum / downside_count.saturating_sub(1).max(1) as f64).sqrt();
    let annualized_volatility_pct = deviation * annualization * 100.0;
    let ratio = |denominator| {
        if denominator > 0.0 {
            excess / denominator
        } else {
            0.0
        }
    };
    let sharpe_ratio = ratio(deviation);
    let sortino_ratio = ratio(downside);
    finite(&[
        annualized_volatility_pct,
        sharpe_ratio,
        sortino_ratio,
        drawdown_fraction,
        gains,
        losses,
    ])?;
    let calmar = if drawdown_fraction > 0.0 {
        annualized_return / (drawdown_fraction * 100.0)
    } else {
        0.0
    };
    let profit_factor = losses > 0.0;
    Ok(BacktestRisk {
        annualized_return_pct: annualized_return.is_finite().then_some(annualized_return),
        annualized_volatility_pct,
        sharpe_ratio,
        sortino_ratio,
        calmar_ratio: calmar.is_finite().then_some(calmar),
        profit_factor: profit_factor
            .then(|| gains / losses)
            .filter(|value| value.is_finite()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_legacy_daily_sample_policy() {
        let observed = [100.0, 80.0, 100.0];
        let report = backtest_risk(&observed, 0.2).unwrap();
        assert_eq!(report.annualized_return_pct, Some(0.0));
        assert_eq!(report.calmar_ratio, Some(0.0));
        assert_eq!(report.profit_factor, Some(1.25));
        let expected_volatility = 0.45 / 2.0_f64.sqrt() * 252.0_f64.sqrt() * 100.0;
        assert!((report.annualized_volatility_pct - expected_volatility).abs() < 1e-10);
        assert!(report.sortino_ratio > report.sharpe_ratio);
        assert_eq!(adjacent_returns(&[100.0, 0.0, 100.0]).unwrap(), [-1.0, 0.0]);
    }

    #[test]
    fn annualizes_by_observations_and_reports_undefined_ratios_as_absent() {
        let mut observed = [80.0; 12];
        observed[11] = 88.0;
        let report = backtest_risk(&observed, 0.0).unwrap();
        let annualized = report.annualized_return_pct.unwrap();
        assert_eq!((annualized * 100.0).round() / 100.0, 640.02);
        assert_eq!(report.profit_factor, None);
        assert_eq!(backtest_risk(&[], 0.0).err(), Some(InvalidEquityHistory));
        let report = backtest_risk(&[100.0], 0.0).unwrap();
        assert_eq!(report.annualized_volatility_pct, 0.0);
        assert_eq!(report.sharpe_ratio, 0.0);
    }
}
