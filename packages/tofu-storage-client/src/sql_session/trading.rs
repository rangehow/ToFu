//! Owner admission for the existing tofu.trading plugin manifest on SQLite.

use serde_json::{Map, Value};
use tofu_db::trading_market_coverage_contract::{self, Dataset};
use tofu_db::trading_replay_read::{Projection, PERFORMANCE_STEPS};

use crate::contract::{
    trading_key_in_owner_scope, trading_market_archive, trading_owner_prefix,
    trading_replay_step_prefix, trading_storage_manifest, TRADING_BATCH, TRADING_GET, TRADING_LIST,
    TRADING_MANIFEST_GET,
    TRADING_PUT,
};

pub(super) fn operation_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Result<Option<&'static str>, ()> {
    if payload.contains_key(trading_market_coverage_contract::projection()) {
        if operation != TRADING_LIST {
            return Err(());
        }
        return Dataset::requested("tofu.trading", "list", payload)
            .map(|dataset| dataset.map(|_| "query"))
            .map_err(|_| ());
    }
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
        TRADING_MANIFEST_GET
            if payload.get("namespace") == trading_storage_manifest().get("namespace") =>
        {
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
            let mutations = payload
                .get("mutations")
                .and_then(Value::as_array)
                .ok_or(())?;
            for mutation in mutations {
                let mutation = mutation.as_object().ok_or(())?;
                match mutation.get("action").and_then(Value::as_str) {
                    Some("put") => admit_owned_put(owner, mutation)?,
                    Some("delete") => admit_holding_delete(owner, mutation)?,
                    _ => return Err(()),
                }
            }
            Ok(Some("command"))
        }
        TRADING_LIST => {
            let filters = payload
                .get("filters")
                .and_then(Value::as_object)
                .ok_or(())?;
            let table = filters
                .get("logical_table")
                .and_then(Value::as_str)
                .ok_or(())?;
            let prefix = payload
                .get("key_prefix")
                .and_then(Value::as_str)
                .ok_or(())?;
            let row_owner = filters
                .get("owner_user_id")
                .and_then(Value::as_u64)
                .ok_or(())?;
            let archive = trading_market_archive();
            if table == archive.table && row_owner == archive.owner {
                if filters.len() == 2
                    && archive.contains_key_prefix(prefix)
                    && payload.get("after_key").is_none_or(|cursor| {
                        cursor.as_str().is_some_and(|key| {
                            key.starts_with(prefix) && archive.contains_key_prefix(key)
                        })
                    })
                {
                    return Ok(Some("query"));
                }
                return Err(());
            }
            let owner_prefix = if let Some(run) = payload.get(PERFORMANCE_STEPS) {
                Projection::requested("tofu.trading", "list", payload).map_err(|_| ())?;
                trading_replay_step_prefix(owner, run.as_str().ok_or(())?).ok_or(())?
            } else {
                trading_owner_prefix(owner, table).ok_or(())?
            };
            if prefix != owner_prefix
                || row_owner != owner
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
    payload
        .get("expected_version")
        .and_then(Value::as_u64)
        .ok_or(())?;
    let row = payload.get("document").ok_or(())?;
    let table = row["logical_table"].as_str().ok_or(())?;
    let prefix = trading_owner_prefix(owner, table).ok_or(())?;
    let key = row["key"].as_str().ok_or(())?;
    if row["owner_user_id"].as_u64() == Some(owner)
        && key.starts_with(&prefix)
        && trading_key_in_owner_scope(owner, key)
        && row["row"].is_object()
        && row["row"]
            .get("user_id")
            .is_none_or(|id| id.as_u64() == Some(owner))
    {
        Ok(())
    } else {
        Err(())
    }
}

fn admit_holding_delete(owner: u64, payload: &Map<String, Value>) -> Result<(), ()> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let prefix = trading_owner_prefix(owner, "trading_holdings").ok_or(())?;
    let key = payload.get("key").and_then(Value::as_str).ok_or(())?;
    let suffix = key
        .strip_prefix(&prefix)
        .filter(|_| key.len() <= 512)
        .ok_or(())?;
    let encoded = URL_SAFE_NO_PAD.decode(suffix).map_err(|_| ())?;
    let [id]: [i64; 1] = serde_json::from_slice(&encoded).map_err(|_| ())?;
    if payload.len() != 3
        || id <= 0
        || crate::contract::trading_row_key(owner, "trading_holdings", &[serde_json::json!(id)])
            .as_deref()
            != Some(key)
        || !payload
            .get("expected_version")
            .and_then(Value::as_u64)
            .is_some_and(|version| version > 0)
    {
        return Err(());
    }
    Ok(())
}
