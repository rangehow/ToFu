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
