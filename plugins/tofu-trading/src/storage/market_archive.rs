//! Convert the shared immutable archive projection to replay inputs.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use tofu_storage_client::contract::TRADING_LIST;
use tofu_storage_client::trading_archive::ArchiveScan;

use super::{RepositoryError, TradingRepository};
use crate::market::Bar;

impl TradingRepository {
    /// Read archived bars for every requested symbol in an inclusive range.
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
        let start = start.to_string();
        let end = end.to_string();
        let mut bars = Vec::new();
        for symbol in unique {
            let mut scan = ArchiveScan::new(symbol, &start, &end)
                .ok_or(RepositoryError::InvalidArchiveSelection)?;
            let mut selected = BTreeMap::new();
            loop {
                let query = scan.query(self.client.owner_id());
                let response = self.client.query(TRADING_LIST, Some(&query), None, None)?;
                let page = scan
                    .accept(&response)
                    .ok_or(RepositoryError::InvalidReceipt)?;
                for row in page.bars {
                    let date: NaiveDate = row
                        .date
                        .parse()
                        .map_err(|_| RepositoryError::InvalidReceipt)?;
                    selected.insert(
                        date,
                        Bar {
                            symbol: symbol.into(),
                            date,
                            open: row.open,
                            close: row.nav,
                        },
                    );
                }
                if !page.has_more {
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
