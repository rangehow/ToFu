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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn dataset_requested_validates_namespace_filters_prefix_cursor_and_index_close_view() {
        let indices = dataset("indices").expect("indices dataset exists in contract");
        let macro_ds = dataset("macro").expect("macro dataset exists in contract");
        assert_eq!(
            indices.prefix(),
            format!("row|{}|{:020}|", indices.table, owner())
        );

        // Without projection key -> Ok(None).
        assert!(Dataset::requested("tofu.trading", "list", &Map::new())
            .expect("no projection")
            .is_none());

        // Standard coverage projection on macro.
        let macro_payload = json!({
            projection(): true,
            "filters": {"logical_table": macro_ds.table, "owner_user_id": owner()},
            "key_prefix": macro_ds.prefix(),
            "after_key": format!("{}abc_1-2", macro_ds.prefix()),
        })
        .as_object()
        .unwrap()
        .clone();
        let macro_proj = Dataset::requested("tofu.trading", "list", &macro_payload)
            .expect("valid macro projection")
            .expect("Some projection");

        let mut doc = json!({
            "row": {
                "id": 1,
                "user_id": owner(),
                macro_ds.date_field.as_str(): "2026-12-01",
                "indicator": "cpi",
                "close": 12.34,
                "secret_note": "drop-me",
            }
        })
        .as_object()
        .unwrap()
        .clone();
        macro_proj.project(&mut doc).expect("projects row");
        assert!(doc["row"].get("id").is_some());
        assert!(doc["row"].get(macro_ds.date_field.as_str()).is_some());
        assert_eq!(doc["row"]["indicator"], "cpi");
        assert!(
            doc["row"].get("close").is_none(),
            "non-index view drops close"
        );
        assert!(doc["row"].get("secret_note").is_none());

        // Index close view is permitted on `indices` and retains `close`, but refused on `macro`.
        let mut macro_close = macro_payload.clone();
        macro_close.insert(projection().into(), json!(index_close_view()));
        assert_eq!(
            Dataset::requested("tofu.trading", "list", &macro_close).err(),
            Some("Invalid trading coverage projection")
        );

        let indices_close_payload = json!({
            projection(): index_close_view(),
            "filters": {"logical_table": indices.table, "owner_user_id": owner()},
            "key_prefix": indices.prefix(),
        })
        .as_object()
        .unwrap()
        .clone();
        let idx_proj = Dataset::requested("tofu.trading", "list", &indices_close_payload)
            .expect("indices close view allowed")
            .expect("Some projection");
        let mut idx_doc = json!({
            "row": {
                "id": 2,
                indices.date_field.as_str(): "2026-12-01",
                "close": 3500.5,
                "volume": 999,
            }
        })
        .as_object()
        .unwrap()
        .clone();
        idx_proj.project(&mut idx_doc).expect("projects index row");
        assert_eq!(idx_doc["row"]["close"], 3500.5);
        assert!(idx_doc["row"].get("volume").is_none());

        // Bad namespace, bad action, bad cursor, or missing row rejected with exact errors.
        assert_eq!(
            Dataset::requested("other.ns", "list", &macro_payload).err(),
            Some("Invalid trading coverage projection")
        );
        assert_eq!(
            Dataset::requested("tofu.trading", "get", &macro_payload).err(),
            Some("Invalid trading coverage projection")
        );
        let mut bad_cursor = macro_payload;
        bad_cursor.insert("after_key".into(), json!("wrong-prefix"));
        assert_eq!(
            Dataset::requested("tofu.trading", "list", &bad_cursor).err(),
            Some("Invalid trading coverage projection")
        );
        let mut missing_row = Map::new();
        assert_eq!(
            idx_proj.project(&mut missing_row).unwrap_err(),
            "Invalid retained trading coverage row"
        );
    }
}
