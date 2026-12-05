//! Historical fixed or volatility-scaled exits evaluated with close evidence.

use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::market::MarketHistory;
use crate::metrics::sample_return_statistics;

// The historical oracle reads twice its 60-day sigma lookback in calendar days
// to cover non-trading days and requires 20 marks for a volatility estimate.
const VOLATILITY_HISTORY_DAYS: u64 = 120;
const VOLATILITY_MIN_MARKS: usize = 20;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum RiskPolicy {
    Fixed {
        stop_loss_pct: f64,
        take_profit_pct: f64,
    },
    Adaptive {
        fallback_stop_loss_pct: f64,
        take_profit_pct: f64,
        sigma_factor: f64,
        min_stop_loss_pct: f64,
        max_stop_loss_pct: f64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskBasis {
    FixedStop,
    AdaptiveStop,
    TakeProfit,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Breach {
    pub basis: RiskBasis,
    pub threshold_pct: f64,
    pub close: f64,
    pub holding_bars: u32,
}

impl RiskPolicy {
    pub(crate) fn valid(self) -> bool {
        let valid = |value: f64| value.is_finite() && value >= 0.0;
        match self {
            Self::Fixed {
                stop_loss_pct,
                take_profit_pct,
            } => valid(stop_loss_pct) && valid(take_profit_pct),
            Self::Adaptive {
                fallback_stop_loss_pct,
                take_profit_pct,
                sigma_factor,
                min_stop_loss_pct,
                max_stop_loss_pct,
            } => {
                [
                    fallback_stop_loss_pct,
                    take_profit_pct,
                    sigma_factor,
                    min_stop_loss_pct,
                    max_stop_loss_pct,
                ]
                .into_iter()
                .all(valid)
                    && min_stop_loss_pct <= max_stop_loss_pct
            }
        }
    }

    pub(crate) fn evaluate(
        self,
        market: &MarketHistory,
        symbol: &str,
        date: NaiveDate,
        entry: f64,
        close: f64,
        bars: u32,
    ) -> Option<Breach> {
        let holding_bars = bars.max(1);
        let (stop, basis, target) = match self {
            Self::Fixed {
                stop_loss_pct,
                take_profit_pct,
            } => (stop_loss_pct, RiskBasis::FixedStop, take_profit_pct),
            Self::Adaptive {
                fallback_stop_loss_pct,
                take_profit_pct,
                sigma_factor,
                min_stop_loss_pct,
                max_stop_loss_pct,
            } => {
                let (stop, basis) = if let Some(volatility) = sigma(market, symbol, date) {
                    let threshold =
                        sigma_factor * volatility * f64::from(holding_bars).sqrt() * 100.0;
                    (
                        threshold.clamp(min_stop_loss_pct, max_stop_loss_pct),
                        RiskBasis::AdaptiveStop,
                    )
                } else {
                    (fallback_stop_loss_pct, RiskBasis::FixedStop)
                };
                (stop, basis, take_profit_pct)
            }
        };
        let change = (close - entry) / entry * 100.0;
        let (basis, threshold_pct) = if change <= -stop {
            (basis, stop)
        } else if change >= target {
            (RiskBasis::TakeProfit, target)
        } else {
            return None;
        };
        Some(Breach {
            basis,
            threshold_pct,
            close,
            holding_bars,
        })
    }
}

fn sigma(market: &MarketHistory, symbol: &str, as_of: NaiveDate) -> Option<f64> {
    let start = as_of
        .checked_sub_days(Days::new(VOLATILITY_HISTORY_DAYS))
        .unwrap_or(NaiveDate::MIN);
    let mut log_prices = market.closes(symbol, start, as_of).map(f64::ln);
    let mut previous = log_prices.next()?;
    let log_returns: Vec<_> = log_prices
        .map(|price| {
            let change = price - previous;
            previous = price;
            change
        })
        .collect();
    if log_returns.len() + 1 < VOLATILITY_MIN_MARKS {
        return None;
    }
    let (_, deviation) = sample_return_statistics(&log_returns).ok()?;
    (deviation > 0.0).then_some(deviation)
}
