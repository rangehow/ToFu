//! Shared cursor and receipt validation for the immutable trading market archive.
//! The caller supplies an authenticated storage.v2 query port.

use serde_json::{json, Map, Value};

use crate::contract::{trading_list_limit, trading_market_archive};

#[derive(Debug)]
pub struct ArchiveBar {
    pub date: String,
    pub nav: Option<f64>,
    pub open: Option<f64>,
    pub acc_nav: Option<f64>,
    pub change_pct: Option<f64>,
}

pub struct ArchivePage {
    pub bars: Vec<ArchiveBar>,
    pub has_more: bool,
}

pub struct ArchiveScan<'a> {
    symbol: &'a str,
    start: &'a str,
    end: &'a str,
    prefix: String,
    after: Option<String>,
}

impl<'a> ArchiveScan<'a> {
    pub fn new(symbol: &'a str, start: &'a str, end: &'a str) -> Option<Self> {
        if !valid_trading_date(start) || !valid_trading_date(end) || start > end {
            return None;
        }
        Some(Self {
            symbol,
            start,
            end,
            prefix: trading_market_archive().symbol_prefix(symbol)?,
            after: None,
        })
    }

    pub fn query(&self, actor: u64) -> Map<String, Value> {
        let archive = trading_market_archive();
        let mut query = Map::from_iter([
            ("user_id".into(), json!(actor)),
            ("key_prefix".into(), json!(self.prefix)),
            (
                "filters".into(),
                json!({"logical_table":archive.table, "owner_user_id":archive.owner}),
            ),
            ("limit".into(), json!(trading_list_limit())),
        ]);
        if let Some(after) = &self.after {
            query.insert("after_key".into(), json!(after));
        }
        query
    }

    /// A page advances the cursor only after all returned envelopes prove
    /// their canonical key, archive scope, version and exclusive ordering.
    pub fn accept(&mut self, receipt: &Value) -> Option<ArchivePage> {
        let archive = trading_market_archive();
        let limit = trading_list_limit();
        let page = receipt.as_array().filter(|rows| rows.len() <= limit)?;
        let mut after = self.after.as_deref().unwrap_or_default();
        let mut bars = Vec::new();
        for receipt in page {
            let document = &receipt["document"];
            let row = document.get("row")?.as_object()?;
            let symbol = row.get("symbol")?.as_str()?;
            let date = row.get("date")?.as_str()?;
            let key = document["key"].as_str()?;
            if key <= after
                || !key.starts_with(&self.prefix)
                || archive.row_key(symbol, date).as_deref() != Some(key)
                || document["logical_table"] != archive.table
                || document["owner_user_id"].as_u64() != Some(archive.owner)
                || document["schema_version"] != 1
                || !receipt["version"]
                    .as_u64()
                    .is_some_and(|version| version > 0)
                || row
                    .get("user_id")
                    .is_some_and(|owner| owner.as_u64() != Some(archive.owner))
                || !valid_trading_date(date)
            {
                return None;
            }
            after = key;
            if symbol == self.symbol && (self.start..=self.end).contains(&date) {
                bars.push(ArchiveBar {
                    date: date.to_owned(),
                    nav: price(row.get("nav"))?,
                    open: price(row.get("open"))?,
                    acc_nav: archived_number(row.get("acc_nav")),
                    change_pct: archived_number(row.get("change_pct")),
                });
            }
        }
        if !after.is_empty() {
            self.after = Some(after.to_owned());
        }
        Some(ArchivePage {
            bars,
            has_more: page.len() == limit,
        })
    }
}

pub fn valid_trading_date(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != 10
        || !bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
    {
        return false;
    }
    // ASCII digits and delimiters were verified before slicing.
    let Ok(year) = raw[..4].parse::<u16>() else {
        return false;
    };
    let Ok(month) = raw[5..7].parse::<u8>() else {
        return false;
    };
    let Ok(day) = raw[8..].parse::<u8>() else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last_day = match month {
        2 => 28 + u8::from(leap),
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return false,
    };
    (1..=last_day).contains(&day)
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
