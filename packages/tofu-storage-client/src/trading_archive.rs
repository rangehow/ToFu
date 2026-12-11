//! Verify retained market archive identities, including the retired importer's
//! numeric primary keys. Both replay and HTTP consume the same selected bars.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::contract::{trading_list_limit, trading_market_archive};

#[derive(Debug)]
pub struct ArchiveBar {
    pub date: String,
    pub nav: Option<f64>,
    pub open: Option<f64>,
    pub acc_nav: Option<f64>,
    pub change_pct: Option<f64>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum BarIdentity {
    LegacyId(i64),
    SymbolDate,
}

enum KeyFamily {
    SymbolDate,
    LegacyId,
}

struct KeyRange {
    family: KeyFamily,
    prefix: String,
}

pub struct ArchiveScan<'a> {
    start: &'a str,
    end: &'a str,
    ranges: VecDeque<KeyRange>,
    after: Option<String>,
    selected: BTreeMap<&'a str, BTreeMap<String, (BarIdentity, Option<ArchiveBar>)>>,
}

impl<'a> ArchiveScan<'a> {
    pub fn new(symbol: &'a str, start: &'a str, end: &'a str) -> Option<Self> {
        Self::for_symbols([symbol], start, end)
    }

    pub fn for_symbols(
        symbols: impl IntoIterator<Item = &'a str>,
        start: &'a str,
        end: &'a str,
    ) -> Option<Self> {
        if !valid_trading_date(start) || !valid_trading_date(end) || start > end {
            return None;
        }
        let archive = trading_market_archive();
        let mut ranges = VecDeque::new();
        let mut prefixes = BTreeSet::new();
        let mut selected = BTreeMap::new();
        for symbol in symbols {
            if selected.insert(symbol, BTreeMap::new()).is_some() {
                return None;
            }
            let prefix = archive.symbol_prefix(symbol)?;
            if prefixes.insert(prefix.clone()) {
                ranges.push_back(KeyRange {
                    family: KeyFamily::SymbolDate,
                    prefix,
                });
            }
        }
        if selected.is_empty() {
            return None;
        }
        // All requested symbols share both legacy scans. A fully converted
        // archive answers each of those ranges with an empty page.
        ranges.extend(
            archive
                .legacy_id_prefixes()
                .into_iter()
                .map(|prefix| KeyRange {
                    family: KeyFamily::LegacyId,
                    prefix,
                }),
        );
        Some(Self {
            start,
            end,
            ranges,
            after: None,
            selected,
        })
    }

    pub fn query(&self, actor: u64) -> Option<Map<String, Value>> {
        let range = self.ranges.front()?;
        let archive = trading_market_archive();
        let mut query = Map::from_iter([
            ("user_id".into(), json!(actor)),
            ("key_prefix".into(), json!(range.prefix)),
            (
                "filters".into(),
                json!({"logical_table":archive.table, "owner_user_id":archive.owner}),
            ),
            ("limit".into(), json!(trading_list_limit())),
        ]);
        if let Some(after) = &self.after {
            query.insert("after_key".into(), json!(after));
        }
        Some(query)
    }

    /// Advance the current range only after every envelope proves its
    /// canonical identity, owner, version and exclusive order.
    pub fn accept(&mut self, receipt: &Value) -> Option<()> {
        let archive = trading_market_archive();
        let range = self.ranges.front()?;
        let limit = trading_list_limit();
        let page = receipt.as_array().filter(|rows| rows.len() <= limit)?;
        let mut after = self.after.as_deref().unwrap_or_default();
        for receipt in page {
            let document = &receipt["document"];
            let row = document.get("row")?.as_object()?;
            let symbol = row.get("symbol")?.as_str()?;
            let date = row.get("date")?.as_str()?;
            let key = document["key"].as_str()?;
            let (identity, canonical) = match range.family {
                KeyFamily::SymbolDate => (BarIdentity::SymbolDate, archive.row_key(symbol, date)?),
                KeyFamily::LegacyId => {
                    let id = row.get("id")?.as_i64()?;
                    (BarIdentity::LegacyId(id), archive.legacy_id_key(id)?)
                }
            };
            if key <= after
                || !key.starts_with(&range.prefix)
                || key != canonical
                || document["logical_table"] != archive.table
                || document["owner_user_id"].as_u64() != Some(archive.owner)
                || document["schema_version"] != 1
                || !receipt["version"]
                    .as_u64()
                    .is_some_and(|version| version > 0)
                || row
                    .get("user_id")
                    .is_some_and(|owner| owner.as_u64() != Some(archive.owner))
                || (matches!(range.family, KeyFamily::SymbolDate) && !valid_trading_date(date))
            {
                return None;
            }
            after = key;
            if !(self.start..=self.end).contains(&date) {
                continue;
            }
            if let Some(selected) = self.selected.get_mut(symbol) {
                if !valid_trading_date(date) {
                    return None;
                }
                if selected
                    .get(date)
                    .is_some_and(|(current, _)| *current >= identity)
                {
                    continue;
                }
                // Current symbol/date keys supersede the old copies. Legacy
                // stores without their historical unique index can contain
                // repeated dates. The newest original ID is authoritative.
                let bar = archive_bar(row, date);
                selected.insert(date.to_owned(), (identity, bar));
            }
        }
        if page.len() == limit {
            self.after = Some(after.to_owned());
        } else {
            self.ranges.pop_front();
            self.after = None;
        }
        Some(())
    }

    pub fn finish(self) -> Option<BTreeMap<&'a str, Vec<ArchiveBar>>> {
        if !self.ranges.is_empty() {
            return None;
        }
        self.selected
            .into_iter()
            .map(|(symbol, dates)| {
                let bars = dates
                    .into_values()
                    .map(|(_, bar)| bar)
                    .collect::<Option<Vec<_>>>()?;
                Some((symbol, bars))
            })
            .collect()
    }
}

fn archive_bar(row: &Map<String, Value>, date: &str) -> Option<ArchiveBar> {
    Some(ArchiveBar {
        date: date.to_owned(),
        nav: price(row.get("nav"))?,
        open: price(row.get("open"))?,
        acc_nav: archived_number(row.get("acc_nav")),
        change_pct: archived_number(row.get("change_pct")),
    })
}

fn date_fields(raw: &str) -> Option<(u16, u8, u8)> {
    let bytes = raw.as_bytes();
    if bytes.len() != 10
        || !bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
    {
        return None;
    }
    // ASCII digits and delimiters were verified before slicing.
    let Ok(year) = raw[..4].parse::<u16>() else {
        return None;
    };
    let Ok(month) = raw[5..7].parse::<u8>() else {
        return None;
    };
    let Ok(day) = raw[8..].parse::<u8>() else {
        return None;
    };
    (day > 0 && day <= days_in_month(year, month)?).then_some((year, month, day))
}

pub fn valid_trading_date(raw: &str) -> bool {
    date_fields(raw).is_some()
}

/// Previous calendar date of a validated four-digit trading date.
pub fn previous_trading_date(raw: &str) -> Option<String> {
    let (mut year, mut month, mut day) = date_fields(raw)?;
    if day > 1 {
        day -= 1;
    } else {
        if month == 1 {
            year = year.checked_sub(1)?;
            month = 12;
        } else {
            month -= 1;
        }
        day = days_in_month(year, month)?;
    }
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn days_in_month(year: u16, month: u8) -> Option<u8> {
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    Some(match month {
        2 => 28 + u8::from(leap),
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    })
}

fn price(value: Option<&Value>) -> Option<Option<f64>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(value) => {
            let price = value
                .as_f64()
                .filter(|price| price.is_finite() && *price >= 0.0)?;
            Some((price > 0.0).then_some(price))
        }
    }
}

// Some archive rows lack these optional display fields. Replay only uses
// the validated open and NAV, while history projects optional finite values.
fn archived_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
}
