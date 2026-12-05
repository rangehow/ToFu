//! Owner admission for the existing tofu.trading plugin manifest on SQLite.

use serde_json::{Map, Value};

use crate::contract::{
    trading_key_in_owner_scope, trading_market_archive, trading_owner_prefix, trading_storage_manifest, TRADING_BATCH, TRADING_GET,
    TRADING_LIST, TRADING_MANIFEST_GET, TRADING_PUT,
};

pub(super) fn operation_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Result<Option<&'static str>, ()> {
    if operation == "plugin.register" {
        let manifest = trading_storage_manifest();
        let submitted = payload.get("manifest").unwrap_or(&Value::Null);
        if submitted["namespace"] != manifest["namespace"] {
            return Ok(None);
        }
        if payload.len() == 2
            && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
            && submitted == manifest
        {
            return Ok(Some("command"));
        }
        return Err(());
    }

    match operation {
        TRADING_MANIFEST_GET if payload.get("namespace") == trading_storage_manifest().get("namespace") => {
            if payload.len() == 2 && payload.get("user_id").and_then(Value::as_u64) == Some(owner) {
                Ok(Some("query"))
            } else {
                Err(())
            }
        }
        TRADING_GET => match payload.get("key").and_then(Value::as_str) {
            Some(key) if trading_key_in_owner_scope(owner, key) => Ok(Some("query")),
            _ => Err(()),
        },
        TRADING_PUT => {
            admit_owned_put(owner, payload)?;
            Ok(Some("command"))
        }
        TRADING_BATCH => {
            let mutations = payload.get("mutations").and_then(Value::as_array).ok_or(())?;
            for mutation in mutations {
                if mutation["action"] != "put" {
                    return Err(());
                }
                admit_owned_put(owner, mutation.as_object().ok_or(())?)?;
            }
            Ok(Some("command"))
        }
        TRADING_LIST => {
            let filters = payload.get("filters").and_then(Value::as_object).ok_or(())?;
            let table = filters.get("logical_table").and_then(Value::as_str).ok_or(())?;
            let prefix = payload.get("key_prefix").and_then(Value::as_str).ok_or(())?;
            let row_owner = filters.get("owner_user_id").and_then(Value::as_u64).ok_or(())?;
            let archive = trading_market_archive();
            if table == archive.table && row_owner == archive.owner {
                if filters.len() == 2 && archive.contains_key_prefix(prefix)
                    && payload.get("after_key").is_none_or(|cursor| {
                        cursor.as_str().is_some_and(|key| key.starts_with(prefix) && archive.contains_key_prefix(key))
                    })
                {
                    return Ok(Some("query"));
                }
                return Err(());
            }
            let owner_prefix = trading_owner_prefix(owner, table).ok_or(())?;
            if prefix != owner_prefix || row_owner != owner
                || payload.get("after_key").is_some_and(|cursor| {
                    cursor.as_str().is_none_or(|key| {
                        !key.starts_with(prefix) || !trading_key_in_owner_scope(owner, key)
                    })
                })
            {
                return Err(());
            }
            Ok(Some("query"))
        }
        _ => Ok(None),
    }
}

fn admit_owned_put(owner: u64, payload: &Map<String, Value>) -> Result<(), ()> {
    payload.get("expected_version").and_then(Value::as_u64).ok_or(())?;
    let row = payload.get("document").ok_or(())?;
    let table = row["logical_table"].as_str().ok_or(())?;
    let prefix = trading_owner_prefix(owner, table).ok_or(())?;
    let key = row["key"].as_str().ok_or(())?;
    if row["owner_user_id"].as_u64() == Some(owner)
        && key.starts_with(&prefix)
        && trading_key_in_owner_scope(owner, key)
        && row["row"].is_object()
        && row["row"].get("user_id").is_none_or(|id| id.as_u64() == Some(owner))
    {
        Ok(())
    } else {
        Err(())
    }
}
