//! Deliver durable waits on an accepted desktop connection observation.

use serde_json::{json, Value};
use tofu_contracts::desktop_device_waits::{self as waits, DELIVER, OBSERVE, PENDING, WAITS};

use super::{integrity_err, NativeRoutes, RouteStorageError, DEVICE_WAIT_PAGE_ROWS};
use crate::routes::sha256_hex;

pub(super) struct Observation<'a> {
    pub owner: i64,
    pub tenant: &'a str,
    pub node_id: &'a str,
    pub credential_id: &'a str,
    pub connection: &'a Value,
    pub observed_at: f64,
}

pub(super) async fn deliver_observation(
    routes: &NativeRoutes,
    observation: Observation<'_>,
) -> Result<(), RouteStorageError> {
    let Observation {
        owner,
        tenant,
        node_id,
        credential_id,
        connection,
        observed_at,
    } = observation;
    let owner =
        u64::try_from(owner).map_err(|_| integrity_err("Invalid desktop connection owner"))?;
    let epoch = connection["connection_epoch"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| integrity_err("Invalid desktop connection epoch"))?;
    let connected_at = connection["connected_at"]
        .as_f64()
        .filter(|at| at.is_finite() && *at > 0.0 && *at <= observed_at)
        .ok_or_else(|| integrity_err("Invalid desktop connection timestamp"))?;
    if !observed_at.is_finite() || observed_at <= 0.0 {
        return Err(integrity_err("Invalid desktop observation timestamp"));
    }
    let observation_ms = (observed_at * 1000.0) as u64;
    let connected_ms = (connected_at * 1000.0) as u64;
    let positive = routes
        .command(
            "credential.touch",
            json!({
                "owner_user_id":owner,OBSERVE:{
                    "agentId":node_id,"credentialId":credential_id,"tenantLabel":tenant,
                    "connectionEpoch":epoch,"connectedAt":connected_ms,"observedAt":observation_ms,
                },
            })
            .as_object()
            .expect("desktop observation is an object")
            .clone(),
            None,
        )
        .await?;
    if positive["observed"] != true {
        return Ok(());
    }
    let after_observation = if positive["newConnection"] == true {
        None
    } else {
        Some(
            positive["previousObservedAt"]
                .as_u64()
                .ok_or_else(|| integrity_err("Desktop observation has no preceding witness"))?,
        )
    };

    // A previous authority returns only observation timing. Its registered
    // waits use the same exact node index, but it cannot resolve selectors.
    let exact_key = waits::lookup_key("id", node_id, sha256_hex);
    let lookup_keys = if let Some(keys) = positive.get("lookupKeys") {
        serde_json::from_value::<Vec<String>>(keys.clone())
            .ok()
            .filter(|keys| keys.first() == Some(&exact_key))
            .ok_or_else(|| integrity_err("Invalid desktop wake lookup keys"))?
    } else {
        vec![exact_key]
    };
    let epoch = positive["connectionEpoch"].as_u64().unwrap_or(epoch);
    let connected_ms = positive["connectedAt"].as_u64().unwrap_or(connected_ms);
    for device_key in lookup_keys {
        let prefix = format!("{owner}:{device_key}:");
        let mut after = String::new();
        loop {
            let page = routes
                .query(
                    "record.list",
                    json!({
                        "namespace":PENDING,"prefix":prefix,"after_key":after,
                        "limit":DEVICE_WAIT_PAGE_ROWS,"user_id":owner,"tenant_id":tenant,
                    })
                    .as_object()
                    .expect("pending wait scan is an object")
                    .clone(),
                )
                .await?;
            let rows = page
                .as_array()
                .filter(|rows| rows.len() <= DEVICE_WAIT_PAGE_ROWS)
                .ok_or_else(|| integrity_err("Invalid desktop wake index page"))?;
            for row in rows {
                let record = &row["value"];
                let key = row["key"]
                    .as_str()
                    .filter(|key| key.starts_with(&prefix) && *key > after.as_str())
                    .ok_or_else(|| integrity_err("Desktop wake index escaped its device cursor"))?;
                if !waits::record_matches(owner, PENDING, key, record)
                    || record["deviceKey"] != device_key
                {
                    return Err(integrity_err(
                        "Desktop wake pointer escaped its owner and device",
                    ));
                }
                after = key.to_owned();
                if let Some(after_observation) = after_observation {
                    let wait_id = record["waitId"]
                        .as_str()
                        .ok_or_else(|| integrity_err("Desktop wake pointer missing waitId"))?;
                    let mut lookup = serde_json::Map::new();
                    lookup.insert("namespace".into(), json!(WAITS));
                    lookup.insert("user_id".into(), json!(owner));
                    lookup.insert("tenant_id".into(), json!(tenant));
                    lookup.insert("key".into(), json!(format!("{owner}:{wait_id}")));
                    let row = routes.query("record.get", lookup).await?;
                    // A new wait can commit after a poll was accepted but before
                    // that older observation is published. A subsequent accepted
                    // heartbeat closes the gap without retrying already busy waits.
                    if row["value"]["state"] != "pending"
                        || !row["value"]["createdAt"].as_u64().is_some_and(|created| {
                            created > after_observation && created <= observation_ms
                        })
                    {
                        continue;
                    }
                }
                let payload = json!({
                    "namespace":WAITS,"user_id":owner,
                    DELIVER:{
                        "waitId":record["waitId"],"agentId":node_id,"credentialId":credential_id,
                        "tenantLabel":tenant,"connectionEpoch":epoch,
                        "connectedAt":connected_ms,"observedAt":observation_ms,
                    },
                });
                // The authority assigns the stable per-wait Turn command. This
                // receipt names this observation so a busy one can be tried at
                // a later reconnect and an ambiguous response can be replayed.
                let receipt = format!("device-wake:{}", sha256_hex(payload.to_string().as_bytes()));
                if let Err(error) = routes
                    .command(
                        "record.put",
                        payload
                            .as_object()
                            .expect("wake request is an object")
                            .clone(),
                        Some(receipt),
                    )
                    .await
                {
                    eprintln!("Desktop wake delivery failed: {}", error.code);
                }
            }
            if rows.len() < DEVICE_WAIT_PAGE_ROWS {
                break;
            }
        }
    }
    Ok(())
}
