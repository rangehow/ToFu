//! Convert the shared immutable archive projection to replay inputs.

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
        let start = start.to_string();
        let end = end.to_string();
        let mut scan = ArchiveScan::for_symbols(symbols.iter().map(String::as_str), &start, &end)
            .ok_or(RepositoryError::InvalidArchiveSelection)?;
        while let Some(query) = scan.query(self.client.owner_id()) {
            let response = self.client.query(TRADING_LIST, Some(&query), None, None)?;
            scan.accept(&response)
                .ok_or(RepositoryError::InvalidReceipt)?;
        }

        let selected = scan.finish().ok_or(RepositoryError::InvalidReceipt)?;
        let mut bars = Vec::new();
        for (symbol, rows) in selected {
            if rows.is_empty() {
                return Err(RepositoryError::MissingArchivedSymbol(symbol.into()));
            }
            for row in rows {
                bars.push(Bar {
                    symbol: symbol.into(),
                    date: row
                        .date
                        .parse()
                        .map_err(|_| RepositoryError::InvalidReceipt)?,
                    open: row.open,
                    close: row.nav,
                });
            }
        }
        Ok(bars)
    }
}
