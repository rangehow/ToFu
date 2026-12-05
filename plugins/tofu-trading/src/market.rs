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
        self.by_symbol
            .get(symbol)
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
