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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::Bar;

    fn d(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn build_history(symbol: &str, start: NaiveDate, closes: &[f64]) -> MarketHistory {
        let bars = closes.iter().enumerate().map(|(idx, &close)| Bar {
            symbol: symbol.into(),
            date: start
                .checked_add_days(Days::new(idx as u64))
                .expect("valid offset"),
            open: Some(close),
            close: Some(close),
        });
        MarketHistory::new(bars).expect("valid market history")
    }

    #[test]
    fn policy_validation_rejects_negative_non_finite_and_inverted_bounds() {
        assert!(RiskPolicy::Fixed {
            stop_loss_pct: 5.0,
            take_profit_pct: 10.0,
        }
        .valid());
        assert!(RiskPolicy::Fixed {
            stop_loss_pct: 0.0,
            take_profit_pct: 0.0,
        }
        .valid());
        assert!(!RiskPolicy::Fixed {
            stop_loss_pct: -0.1,
            take_profit_pct: 10.0,
        }
        .valid());
        assert!(!RiskPolicy::Fixed {
            stop_loss_pct: 5.0,
            take_profit_pct: f64::NAN,
        }
        .valid());
        assert!(!RiskPolicy::Fixed {
            stop_loss_pct: f64::INFINITY,
            take_profit_pct: 10.0,
        }
        .valid());

        assert!(RiskPolicy::Adaptive {
            fallback_stop_loss_pct: 8.0,
            take_profit_pct: 15.0,
            sigma_factor: 2.0,
            min_stop_loss_pct: 5.0,
            max_stop_loss_pct: 5.0,
        }
        .valid());
        assert!(!RiskPolicy::Adaptive {
            fallback_stop_loss_pct: 8.0,
            take_profit_pct: 15.0,
            sigma_factor: 2.0,
            min_stop_loss_pct: 12.0,
            max_stop_loss_pct: 8.0,
        }
        .valid());
        assert!(!RiskPolicy::Adaptive {
            fallback_stop_loss_pct: 8.0,
            take_profit_pct: 15.0,
            sigma_factor: -1.0,
            min_stop_loss_pct: 4.0,
            max_stop_loss_pct: 12.0,
        }
        .valid());
        assert!(!RiskPolicy::Adaptive {
            fallback_stop_loss_pct: f64::NAN,
            take_profit_pct: 15.0,
            sigma_factor: 2.0,
            min_stop_loss_pct: 4.0,
            max_stop_loss_pct: 12.0,
        }
        .valid());
    }

    #[test]
    fn fixed_policy_enforces_exact_boundaries_and_stop_loss_precedence_over_take_profit() {
        let empty = MarketHistory::new(std::iter::empty()).expect("empty history");
        let date = d(2025, 3, 1);
        let policy = RiskPolicy::Fixed {
            stop_loss_pct: 10.0,
            take_profit_pct: 20.0,
        };

        // Strictly inside (-10%, +20%) does not breach.
        assert_eq!(
            policy.evaluate(&empty, "600519", date, 100.0, 90.01, 3),
            None
        );
        assert_eq!(
            policy.evaluate(&empty, "600519", date, 100.0, 119.99, 3),
            None
        );

        // Exact -10% stop-loss boundary triggers FixedStop; bars=0 clamps to 1.
        let stop = policy
            .evaluate(&empty, "600519", date, 100.0, 90.0, 0)
            .expect("stop breach");
        assert_eq!(
            stop,
            Breach {
                basis: RiskBasis::FixedStop,
                threshold_pct: 10.0,
                close: 90.0,
                holding_bars: 1,
            }
        );

        // Exact +20% target triggers TakeProfit.
        let tp = policy
            .evaluate(&empty, "600519", date, 100.0, 120.0, 5)
            .expect("take profit breach");
        assert_eq!(
            tp,
            Breach {
                basis: RiskBasis::TakeProfit,
                threshold_pct: 20.0,
                close: 120.0,
                holding_bars: 5,
            }
        );

        // When both stop_loss_pct == 0 and take_profit_pct == 0 at 0% change, stop-loss wins.
        let zero_policy = RiskPolicy::Fixed {
            stop_loss_pct: 0.0,
            take_profit_pct: 0.0,
        };
        let tie = zero_policy
            .evaluate(&empty, "600519", date, 100.0, 100.0, 2)
            .expect("tie breach");
        assert_eq!(tie.basis, RiskBasis::FixedStop);
        assert_eq!(tie.threshold_pct, 0.0);
    }

    #[test]
    fn adaptive_policy_falls_back_without_volatility_and_clamps_sigma_stop_before_take_profit() {
        let start = d(2025, 1, 1);
        let policy = RiskPolicy::Adaptive {
            fallback_stop_loss_pct: 9.0,
            take_profit_pct: 15.0,
            sigma_factor: 2.0,
            min_stop_loss_pct: 4.0,
            max_stop_loss_pct: 12.0,
        };

        // Fewer than 20 marks -> falls back to FixedStop using fallback_stop_loss_pct.
        let short_closes: Vec<f64> = (0..19)
            .map(|i| if i % 2 == 0 { 100.0 } else { 103.0 })
            .collect();
        let short_hist = build_history("600519", start, &short_closes);
        let short_as_of = start.checked_add_days(Days::new(18)).unwrap();
        let fallback_breach = policy
            .evaluate(&short_hist, "600519", short_as_of, 100.0, 91.0, 4)
            .expect("fallback stop");
        assert_eq!(fallback_breach.basis, RiskBasis::FixedStop);
        assert_eq!(fallback_breach.threshold_pct, 9.0);

        // Flat 25 marks (sigma == 0) -> also falls back to FixedStop.
        let flat_hist = build_history("600519", start, &[100.0; 25]);
        let as_of = start.checked_add_days(Days::new(24)).unwrap();
        let flat_breach = policy
            .evaluate(&flat_hist, "600519", as_of, 100.0, 91.0, 4)
            .expect("flat fallback stop");
        assert_eq!(flat_breach.basis, RiskBasis::FixedStop);

        // Tiny volatility clamps to min_stop_loss_pct (4.0) with AdaptiveStop.
        let low_vol_closes: Vec<f64> = (0..25)
            .map(|i| if i % 2 == 0 { 100.0 } else { 100.1 })
            .collect();
        let low_vol = build_history("600519", start, &low_vol_closes);
        let min_clamped = policy
            .evaluate(&low_vol, "600519", as_of, 100.0, 96.0, 1)
            .expect("min clamped adaptive stop");
        assert_eq!(min_clamped.basis, RiskBasis::AdaptiveStop);
        assert_eq!(min_clamped.threshold_pct, 4.0);

        // High volatility clamps to max_stop_loss_pct (12.0) with AdaptiveStop,
        // and a gain >= 15% triggers TakeProfit when adaptive stop does not fire.
        let high_vol_closes: Vec<f64> = (0..25)
            .map(|i| if i % 2 == 0 { 100.0 } else { 115.0 })
            .collect();
        let high_vol = build_history("600519", start, &high_vol_closes);
        assert_eq!(
            policy.evaluate(&high_vol, "600519", as_of, 100.0, 89.0, 4),
            None
        );
        let max_clamped = policy
            .evaluate(&high_vol, "600519", as_of, 100.0, 88.0, 4)
            .expect("max clamped adaptive stop");
        assert_eq!(max_clamped.basis, RiskBasis::AdaptiveStop);
        assert_eq!(max_clamped.threshold_pct, 12.0);

        let tp = policy
            .evaluate(&high_vol, "600519", as_of, 100.0, 115.0, 4)
            .expect("take profit under adaptive policy");
        assert_eq!(tp.basis, RiskBasis::TakeProfit);
        assert_eq!(tp.threshold_pct, 15.0);
    }
}
