//! Compact reads of shared historical observations. Only the index view exposes closes.
//! The retained trading storage catalog binds the wire flag and each table.

use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dataset {
    pub table: String,
    pub date_field: String,
    pub group_field: Option<String>,
    #[serde(default)]
    pub groups: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct MarketArchive {
    #[serde(rename = "ownerUserId")]
    owner: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Coverage {
    projection: String,
    index_close_view: String,
    datasets: BTreeMap<String, Dataset>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Contract {
    market_archive: MarketArchive,
    market_coverage: Coverage,
}

fn contract() -> &'static Contract {
    static CONTRACT: OnceLock<Contract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!("../../../contracts/trading_storage_v1.json"))
            .expect("trading market coverage contract")
    })
}

pub fn owner() -> u64 {
    contract().market_archive.owner
}

pub fn projection() -> &'static str {
    &contract().market_coverage.projection
}

pub fn index_close_view() -> &'static str {
    &contract().market_coverage.index_close_view
}

pub fn dataset(name: &str) -> Option<&'static Dataset> {
    contract().market_coverage.datasets.get(name)
}

impl Dataset {
    pub fn prefix(&self) -> String {
        format!("row|{}|{:020}|", self.table, owner())
    }

    pub fn requested(
        namespace: &str,
        action: &str,
        payload: &Map<String, Value>,
    ) -> Result<Option<Projection>, &'static str> {
        const INVALID: &str = "Invalid trading coverage projection";
        if !payload.contains_key(projection()) {
            return Ok(None);
        }
        if namespace != "tofu.trading" || action != "list" {
            return Err(INVALID);
        }
        let filters = payload
            .get("filters")
            .and_then(Value::as_object)
            .ok_or(INVALID)?;
        let table = filters
            .get("logical_table")
            .and_then(Value::as_str)
            .ok_or(INVALID)?;
        let dataset = contract()
            .market_coverage
            .datasets
            .values()
            .find(|dataset| dataset.table == table)
            .ok_or(INVALID)?;
        if filters.len() != 2
            || filters.get("owner_user_id").and_then(Value::as_u64) != Some(owner())
            || payload.get("key_prefix").and_then(Value::as_str) != Some(dataset.prefix().as_str())
            || !dataset.cursor_allowed(payload.get("after_key"))
        {
            return Err(INVALID);
        }
        let index_close = match payload.get(projection()) {
            Some(Value::Bool(true)) => false,
            Some(Value::String(view))
                if view == index_close_view()
                    && contract()
                        .market_coverage
                        .datasets
                        .get("indices")
                        .is_some_and(|indices| indices.table == dataset.table) =>
            {
                true
            }
            _ => return Err(INVALID),
        };
        Ok(Some(Projection {
            dataset,
            index_close,
        }))
    }

    fn cursor_allowed(&self, after: Option<&Value>) -> bool {
        after.is_none_or(|value| {
            value.as_str().is_some_and(|key| {
                key.len() <= 512
                    && key.strip_prefix(&self.prefix()).is_some_and(|id| {
                        !id.is_empty()
                            && id.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
                            })
                    })
            })
        })
    }
}

#[derive(Clone, Copy)]
pub struct Projection {
    dataset: &'static Dataset,
    index_close: bool,
}

impl Projection {
    /// Preserve key evidence and close values only for the shared index archive.
    pub fn project(&self, document: &mut Map<String, Value>) -> Result<(), &'static str> {
        let row = document
            .get_mut("row")
            .and_then(Value::as_object_mut)
            .ok_or("Invalid retained trading coverage row")?;
        row.retain(|field, _| {
            field == "id"
                || field == "user_id"
                || field == &self.dataset.date_field
                || self.dataset.group_field.as_ref() == Some(field)
                || (self.index_close && field == "close")
        });
        Ok(())
    }
}
