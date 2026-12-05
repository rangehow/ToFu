//! Read-only conversion of archived market rows to validated replay inputs.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use serde_json::{Map, Value};
use tofu_storage_client::contract::{trading_list_limit, trading_market_archive};

use super::{decode_trading_receipt, RepositoryError, TradingRepository};
use crate::market::Bar;

impl TradingRepository {
    /// Read archived bars for every requested symbol in an inclusive range.
    /// The archive's zero/open convention means unavailable at the next open.
    pub fn archived_bars(
        &self,
        symbols: &[String],
        start: NaiveDate,
        end: NaiveDate,
    ) -> Result<Vec<Bar>, RepositoryError> {
        let unique: BTreeSet<&str> = symbols.iter().map(String::as_str).collect();
        if unique.is_empty() || unique.len() != symbols.len() || start > end {
            return Err(RepositoryError::InvalidArchiveSelection);
        }
        let archive = trading_market_archive();
        let limit = trading_list_limit();
        let mut bars = Vec::new();
        for symbol in unique {
            let prefix = archive
                .symbol_prefix(symbol)
                .ok_or(RepositoryError::InvalidArchiveSelection)?;
            let mut after = None;
            let mut selected = BTreeMap::new();
            loop {
                let page = self.list_page(
                    archive.table,
                    archive.owner,
                    &prefix,
                    after.as_deref(),
                    limit,
                    |receipt| {
                        decode_trading_receipt(archive.table, archive.owner, receipt, |row| {
                            archive
                                .row_key(text(row, "symbol")?, text(row, "date")?)
                                .ok_or(RepositoryError::InvalidReceipt)
                        })
                    },
                )?;
                let more = page.len() == limit;
                after = page.last().map(|row| row.key.clone());
                for stored in page {
                    let row = stored.data;
                    if text(&row, "symbol")? != symbol {
                        continue;
                    }
                    let date_text = text(&row, "date")?;
                    let date: NaiveDate = date_text
                        .parse()
                        .map_err(|_| RepositoryError::InvalidReceipt)?;
                    if date.to_string() != date_text {
                        return Err(RepositoryError::InvalidReceipt);
                    }
                    if (start..=end).contains(&date) {
                        selected.insert(
                            date,
                            Bar {
                                symbol: symbol.into(),
                                date,
                                open: archived_price(&row, "open")?,
                                // The historical writer stored the close or fund NAV in `nav`.
                                close: archived_price(&row, "nav")?,
                            },
                        );
                    }
                }
                if !more {
                    break;
                }
            }
            if selected.is_empty() {
                return Err(RepositoryError::MissingArchivedSymbol(symbol.into()));
            }
            bars.extend(selected.into_values());
        }
        Ok(bars)
    }
}

fn text<'a>(row: &'a Map<String, Value>, name: &str) -> Result<&'a str, RepositoryError> {
    row.get(name)
        .and_then(Value::as_str)
        .ok_or(RepositoryError::InvalidReceipt)
}

fn archived_price(row: &Map<String, Value>, field: &str) -> Result<Option<f64>, RepositoryError> {
    match row.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let price = value
                .as_f64()
                .filter(|price| price.is_finite() && *price >= 0.0)
                .ok_or(RepositoryError::InvalidReceipt)?;
            Ok((price > 0.0).then_some(price))
        }
    }
}
