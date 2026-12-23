//! Validated historical bars indexed by symbol and exchange trading day.

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Bound::{Excluded, Included};
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bar {
    pub symbol: String,
    pub date: NaiveDate,
    pub open: Option<f64>,
    pub close: Option<f64>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum MarketError {
    InvalidSymbol,
    InvalidPrice { symbol: String, date: NaiveDate },
    DuplicateBar { symbol: String, date: NaiveDate },
}

impl fmt::Display for MarketError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSymbol => write!(output, "Historical bar has an invalid symbol"),
            Self::InvalidPrice { symbol, date } => {
                write!(
                    output,
                    "Historical bar for {symbol} on {date} has an invalid price"
                )
            }
            Self::DuplicateBar { symbol, date } => {
                write!(output, "Duplicate historical bar for {symbol} on {date}")
            }
        }
    }
}

impl std::error::Error for MarketError {}

#[derive(Clone, Copy)]
pub(crate) struct Quote {
    pub open: Option<f64>,
    pub close: Option<f64>,
}

/// Immutable inputs to a single replay. An absent price is represented as null.
pub struct MarketHistory {
    by_symbol: BTreeMap<String, BTreeMap<NaiveDate, Quote>>,
    dates: BTreeSet<NaiveDate>,
    digest: OnceLock<[u8; 32]>,
}

impl MarketHistory {
    pub fn trading_dates(
        &self,
        start: NaiveDate,
        end: NaiveDate,
    ) -> impl Iterator<Item = NaiveDate> + '_ {
        (start <= end)
            .then(|| self.dates.range(start..=end))
            .into_iter()
            .flatten()
            .copied()
    }

    pub fn new(bars: impl IntoIterator<Item = Bar>) -> Result<Self, MarketError> {
        let mut history = Self {
            by_symbol: BTreeMap::new(),
            dates: BTreeSet::new(),
            digest: OnceLock::new(),
        };
        for Bar {
            symbol,
            date,
            open,
            close,
        } in bars
        {
            if symbol.is_empty() || symbol.chars().any(char::is_whitespace) {
                return Err(MarketError::InvalidSymbol);
            }
            if [open, close]
                .into_iter()
                .flatten()
                .any(|price| !price.is_finite() || price <= 0.0)
            {
                return Err(MarketError::InvalidPrice { symbol, date });
            }
            let by_date = history.by_symbol.entry(symbol.clone()).or_default();
            if by_date.insert(date, Quote { open, close }).is_some() {
                return Err(MarketError::DuplicateBar { symbol, date });
            }
            history.dates.insert(date);
        }
        Ok(history)
    }

    pub(crate) fn first_date(&self, start: NaiveDate, end: NaiveDate) -> Option<NaiveDate> {
        if start > end {
            return None;
        }
        self.dates.range(start..=end).next().copied()
    }

    pub(crate) fn days_through(&self, start: NaiveDate, through: NaiveDate) -> Option<usize> {
        if through < start || !self.dates.contains(&through) {
            return None;
        }
        Some(self.dates.range(start..=through).count())
    }

    pub(crate) fn digest(&self) -> &[u8; 32] {
        self.digest.get_or_init(|| {
            let mut digest = Sha256::new();
            digest.update(b"tofu.trading.market-history/v1\0");
            for (symbol, bars) in &self.by_symbol {
                digest.update((symbol.len() as u64).to_be_bytes());
                digest.update(symbol.as_bytes());
                digest.update((bars.len() as u64).to_be_bytes());
                for (date, mark) in bars {
                    digest.update(date.num_days_from_ce().to_be_bytes());
                    for price in [mark.open, mark.close] {
                        // All admitted prices are finite, so the all-ones
                        // NaN representation can stand for a missing quote.
                        digest.update(price.map_or(u64::MAX, f64::to_bits).to_be_bytes());
                    }
                }
            }
            digest.finalize().into()
        })
    }

    pub(crate) fn next_date(&self, after: NaiveDate, end: NaiveDate) -> Option<NaiveDate> {
        if after >= end {
            return None;
        }
        self.dates
            .range((Excluded(after), Included(end)))
            .next()
            .copied()
    }

    pub(crate) fn quote(&self, symbol: &str, date: NaiveDate) -> Option<Quote> {
        self.by_symbol.get(symbol)?.get(&date).copied()
    }

    pub(crate) fn closes(
        &self,
        symbol: &str,
        start: NaiveDate,
        end: NaiveDate,
    ) -> impl Iterator<Item = f64> + '_ {
        (start <= end)
            .then(|| self.by_symbol.get(symbol))
            .flatten()
            .into_iter()
            .flat_map(move |bars| bars.range(start..=end))
            .filter_map(|(_, quote)| quote.close)
    }

    pub(crate) fn next_bar_date(
        &self,
        symbol: &str,
        after: NaiveDate,
        end: NaiveDate,
    ) -> Option<NaiveDate> {
        if after >= end {
            return None;
        }
        self.by_symbol
            .get(symbol)?
            .range((Excluded(after), Included(end)))
            .next()
            .map(|(date, _)| *date)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn bar(symbol: &str, date: NaiveDate, open: Option<f64>, close: Option<f64>) -> Bar {
        Bar {
            symbol: symbol.into(),
            date,
            open,
            close,
        }
    }

    #[test]
    fn empty_history_reports_no_dates_quotes_or_closes() {
        let history = MarketHistory::new(std::iter::empty()).expect("empty history");
        let start = d(2025, 1, 1);
        let end = d(2025, 12, 31);
        assert_eq!(history.trading_dates(start, end).count(), 0);
        assert_eq!(history.first_date(start, end), None);
        assert_eq!(history.next_date(start, end), None);
        assert_eq!(history.days_through(start, end), None);
        assert!(history.quote("600519", start).is_none());
        assert_eq!(history.closes("600519", start, end).count(), 0);
        assert_eq!(history.next_bar_date("600519", start, end), None);
    }

    #[test]
    fn unsorted_bars_canonicalize_identically_and_gap_quotes_are_handled_cleanly() {
        let d1 = d(2025, 1, 2);
        let d2 = d(2025, 1, 3);
        let d3 = d(2025, 1, 6);

        let ordered = MarketHistory::new([
            bar("510300", d1, Some(4.0), Some(4.1)),
            bar("510300", d2, Some(4.1), None),
            bar("510300", d3, None, Some(4.3)),
            bar("600519", d2, Some(1500.0), Some(1510.0)),
        ])
        .expect("ordered");
        let reversed = MarketHistory::new([
            bar("600519", d2, Some(1500.0), Some(1510.0)),
            bar("510300", d3, None, Some(4.3)),
            bar("510300", d2, Some(4.1), None),
            bar("510300", d1, Some(4.0), Some(4.1)),
        ])
        .expect("reversed");

        // Canonical digest is invariant to input bar order.
        assert_eq!(ordered.digest(), reversed.digest());

        // Digest changes when a quote value or presence changes.
        let modified = MarketHistory::new([
            bar("510300", d1, Some(4.0), Some(4.1)),
            bar("510300", d2, Some(4.1), Some(4.2)),
            bar("510300", d3, None, Some(4.3)),
            bar("600519", d2, Some(1500.0), Some(1510.0)),
        ])
        .expect("modified");
        assert_ne!(ordered.digest(), modified.digest());

        assert_eq!(
            ordered.trading_dates(d1, d3).collect::<Vec<_>>(),
            vec![d1, d2, d3]
        );
        assert_eq!(ordered.trading_dates(d3, d1).count(), 0);
        assert_eq!(ordered.first_date(d3, d1), None);
        assert_eq!(ordered.closes("510300", d3, d1).count(), 0);
        assert_eq!(ordered.days_through(d1, d2), Some(2));
        assert_eq!(ordered.days_through(d2, d1), None);
        assert_eq!(ordered.days_through(d1, d(2025, 1, 4)), None);

        // closes skips None-close gap bars while preserving remaining closes.
        assert_eq!(
            ordered.closes("510300", d1, d3).collect::<Vec<_>>(),
            vec![4.1, 4.3]
        );
        // next_bar_date follows per-symbol bars, unlike global next_date.
        assert_eq!(ordered.next_date(d1, d3), Some(d2));
        assert_eq!(ordered.next_bar_date("600519", d1, d3), Some(d2));
        assert_eq!(ordered.next_bar_date("600519", d2, d3), None);
        assert_eq!(ordered.next_date(d3, d3), None);
    }

    #[test]
    fn invalid_symbols_non_finite_non_positive_prices_and_duplicates_are_rejected() {
        let day = d(2025, 2, 10);

        for bad_sym in ["", "600 519", "600519\n", "\t"] {
            assert_eq!(
                MarketHistory::new([bar(bad_sym, day, Some(10.0), Some(10.5))]).err(),
                Some(MarketError::InvalidSymbol),
                "expected InvalidSymbol for {bad_sym:?}"
            );
        }

        for bad_price in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                MarketHistory::new([bar("600519", day, Some(bad_price), Some(10.0))]).err(),
                Some(MarketError::InvalidPrice {
                    symbol: "600519".into(),
                    date: day,
                })
            );
            assert_eq!(
                MarketHistory::new([bar("600519", day, Some(10.0), Some(bad_price))]).err(),
                Some(MarketError::InvalidPrice {
                    symbol: "600519".into(),
                    date: day,
                })
            );
        }

        assert_eq!(
            MarketHistory::new([
                bar("600519", day, Some(10.0), Some(11.0)),
                bar("600519", day, Some(10.5), Some(11.5)),
            ])
            .err(),
            Some(MarketError::DuplicateBar {
                symbol: "600519".into(),
                date: day,
            })
        );
    }
}
