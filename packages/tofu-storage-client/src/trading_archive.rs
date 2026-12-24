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

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(
        key: String,
        symbol: &str,
        date: &str,
        id: Option<i64>,
        nav: Value,
        open: Value,
    ) -> Value {
        let archive = trading_market_archive();
        let mut row = json!({
            "symbol": symbol,
            "date": date,
            "nav": nav,
            "open": open,
            "acc_nav": 2.5,
            "change_pct": 0.75,
        });
        if let Some(id) = id {
            row["id"] = json!(id);
        }
        json!({
            "version": 1,
            "document": {
                "key": key,
                "logical_table": archive.table,
                "owner_user_id": archive.owner,
                "schema_version": 1,
                "row": row,
            }
        })
    }

    #[test]
    fn validates_trading_dates_and_computes_previous_calendar_dates() {
        for valid in [
            "2024-02-29",
            "2000-02-29",
            "2023-02-28",
            "2026-12-31",
            "0001-01-01",
        ] {
            assert!(valid_trading_date(valid), "{valid} should be valid");
        }
        for invalid in [
            "",
            "2024-2-29",
            "2024/02/29",
            "2023-02-29",
            "1900-02-29",
            "2024-00-10",
            "2024-13-01",
            "2024-04-31",
            "2024-01-00",
            "abcd-01-01",
        ] {
            assert!(!valid_trading_date(invalid), "{invalid} should be invalid");
            assert_eq!(previous_trading_date(invalid), None, "{invalid}");
        }

        assert_eq!(
            previous_trading_date("2024-03-01").as_deref(),
            Some("2024-02-29")
        );
        assert_eq!(
            previous_trading_date("2023-03-01").as_deref(),
            Some("2023-02-28")
        );
        assert_eq!(
            previous_trading_date("2024-01-01").as_deref(),
            Some("2023-12-31")
        );
        assert_eq!(
            previous_trading_date("2024-05-15").as_deref(),
            Some("2024-05-14")
        );
        assert_eq!(previous_trading_date("0000-01-01"), None);
    }

    #[test]
    fn archive_scan_constructor_rejects_invalid_ranges_empty_and_duplicate_symbols() {
        assert!(ArchiveScan::new("000001", "2024-05-10", "2024-05-01").is_none());
        assert!(ArchiveScan::new("000001", "2024-02-30", "2024-03-01").is_none());
        assert!(ArchiveScan::new("000001", "2024-03-01", "not-a-date").is_none());
        assert!(
            ArchiveScan::for_symbols(std::iter::empty::<&str>(), "2024-01-01", "2024-01-02")
                .is_none()
        );
        assert!(
            ArchiveScan::for_symbols(["000001", "000001"], "2024-01-01", "2024-01-02").is_none()
        );
    }

    #[test]
    fn archive_scan_resolves_symbol_date_and_legacy_precedence_across_ranges() {
        let archive = trading_market_archive();
        let mut scan = ArchiveScan::new("510300", "2024-01-02", "2024-01-04").expect("valid scan");

        // Premature finish before draining all ranges is refused.
        assert!(ArchiveScan::new("510300", "2024-01-02", "2024-01-04")
            .unwrap()
            .finish()
            .is_none());

        // Range 0: SymbolDate prefix for 510300.
        let q0 = scan.query(7).expect("symbol range query");
        assert_eq!(q0["user_id"], 7);
        assert_eq!(q0["limit"], trading_list_limit());
        assert!(q0.get("after_key").is_none());

        // Provide one in-range bar (2024-01-02) and one out-of-range bar (2024-01-01).
        let mut sym_rows = vec![
            envelope(
                archive.row_key("510300", "2024-01-01").unwrap(),
                "510300",
                "2024-01-01",
                None,
                json!(1.0),
                json!(1.0),
            ),
            envelope(
                archive.row_key("510300", "2024-01-02").unwrap(),
                "510300",
                "2024-01-02",
                None,
                json!(4.25),
                json!(0.0), // zero price maps to None
            ),
        ];
        sym_rows.sort_by(|a, b| {
            a["document"]["key"]
                .as_str()
                .cmp(&b["document"]["key"].as_str())
        });
        scan.accept(&Value::Array(sym_rows))
            .expect("symbol-date page accepted");

        // Remaining ranges: legacy ID prefixes.
        let mut legacy_submitted = false;
        while let Some(query) = scan.query(7) {
            let prefix = query["key_prefix"].as_str().unwrap();
            let k1 = archive.legacy_id_key(10).unwrap();
            let k2 = archive.legacy_id_key(20).unwrap();
            let k3 = archive.legacy_id_key(30).unwrap();
            if !legacy_submitted
                && k1.starts_with(prefix)
                && k2.starts_with(prefix)
                && k3.starts_with(prefix)
            {
                let mut rows = vec![
                    // Older legacy copy for 2024-01-02 must NOT supersede SymbolDate!
                    envelope(
                        k1,
                        "510300",
                        "2024-01-02",
                        Some(10),
                        json!(9.99),
                        json!(9.99),
                    ),
                    // Lower legacy ID for 2024-01-03 superseded by higher legacy ID (30).
                    envelope(
                        k2,
                        "510300",
                        "2024-01-03",
                        Some(20),
                        json!(3.10),
                        json!(3.00),
                    ),
                    envelope(
                        k3,
                        "510300",
                        "2024-01-03",
                        Some(30),
                        json!(3.50),
                        Value::Null,
                    ),
                ];
                rows.sort_by(|a, b| {
                    a["document"]["key"]
                        .as_str()
                        .cmp(&b["document"]["key"].as_str())
                });
                scan.accept(&Value::Array(rows))
                    .expect("legacy page accepted");
                legacy_submitted = true;
            } else {
                scan.accept(&json!([]))
                    .expect("empty legacy range accepted");
            }
        }
        assert!(
            legacy_submitted,
            "legacy prefix must have matched numeric IDs"
        );
        assert!(scan.query(7).is_none());

        let finished = scan.finish().expect("completed scan finishes cleanly");
        let bars = &finished["510300"];
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].date, "2024-01-02");
        assert_eq!(bars[0].nav, Some(4.25));
        assert_eq!(bars[0].open, None);
        assert_eq!(bars[0].acc_nav, Some(2.5));
        assert_eq!(bars[0].change_pct, Some(0.75));
        assert_eq!(bars[1].date, "2024-01-03");
        assert_eq!(bars[1].nav, Some(3.50));
        assert_eq!(bars[1].open, None);
    }

    #[test]
    fn archive_scan_advances_after_key_cursor_on_full_page() {
        let archive = trading_market_archive();
        let limit = trading_list_limit();
        let mut scan = ArchiveScan::new("510300", "2020-01-01", "2025-12-31").expect("valid scan");

        // Generate `limit` valid dates strictly sorted by canonical key.
        let mut date = "2024-12-31".to_owned();
        let mut rows = Vec::with_capacity(limit);
        for _ in 0..limit {
            let key = archive.row_key("510300", &date).unwrap();
            rows.push(envelope(key, "510300", &date, None, json!(1.5), json!(1.4)));
            date = previous_trading_date(&date).unwrap();
        }
        rows.sort_by(|a, b| {
            a["document"]["key"]
                .as_str()
                .cmp(&b["document"]["key"].as_str())
        });
        let last_key = rows.last().unwrap()["document"]["key"]
            .as_str()
            .unwrap()
            .to_owned();

        scan.accept(&Value::Array(rows))
            .expect("full page accepted");
        let next_query = scan.query(7).expect("cursor continuation query");
        assert_eq!(
            next_query.get("after_key").and_then(Value::as_str),
            Some(last_key.as_str())
        );

        // Sending a duplicate key <= after_key is refused.
        let dup_row = envelope(
            last_key,
            "510300",
            "2024-12-31",
            None,
            json!(1.5),
            json!(1.4),
        );
        assert!(scan.accept(&Value::Array(vec![dup_row])).is_none());
    }

    #[test]
    fn archive_scan_refuses_corrupt_envelopes_and_negative_prices() {
        let archive = trading_market_archive();
        let good_key = archive.row_key("510300", "2024-01-02").unwrap();

        // Non-array receipt refused.
        let mut scan = ArchiveScan::new("510300", "2024-01-01", "2024-01-10").unwrap();
        assert!(scan.accept(&json!({"not": "array"})).is_none());

        // Wrong owner_user_id refused.
        let mut bad_owner = envelope(
            good_key.clone(),
            "510300",
            "2024-01-02",
            None,
            json!(1.0),
            json!(1.0),
        );
        bad_owner["document"]["owner_user_id"] = json!(archive.owner + 1);
        assert!(scan.accept(&json!([bad_owner])).is_none());

        // Zero version refused.
        let mut zero_ver = envelope(
            good_key.clone(),
            "510300",
            "2024-01-02",
            None,
            json!(1.0),
            json!(1.0),
        );
        zero_ver["version"] = json!(0);
        assert!(scan.accept(&json!([zero_ver])).is_none());

        // Wrong schema_version refused.
        let mut bad_schema = envelope(
            good_key.clone(),
            "510300",
            "2024-01-02",
            None,
            json!(1.0),
            json!(1.0),
        );
        bad_schema["document"]["schema_version"] = json!(2);
        assert!(scan.accept(&json!([bad_schema])).is_none());

        // Mismatched row.user_id refused.
        let mut bad_row_owner = envelope(
            good_key.clone(),
            "510300",
            "2024-01-02",
            None,
            json!(1.0),
            json!(1.0),
        );
        bad_row_owner["document"]["row"]["user_id"] = json!(archive.owner + 9);
        assert!(scan.accept(&json!([bad_row_owner])).is_none());

        // Negative nav causes finish() to return None.
        let neg_nav = envelope(
            good_key,
            "510300",
            "2024-01-02",
            None,
            json!(-1.0),
            json!(1.0),
        );
        scan.accept(&json!([neg_nav]))
            .expect("envelope itself is well-formed");
        while scan.query(7).is_some() {
            scan.accept(&json!([])).unwrap();
        }
        assert!(scan.finish().is_none());
    }
}
