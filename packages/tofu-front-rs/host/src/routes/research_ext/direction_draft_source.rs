//! Resolve a directional publication only when its complete original run is provable.

use super::{valid_task_id, RUNS_NAMESPACE};
use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Value};
use tofu_contracts::research_discovery_birth::index_key;
use tofu_contracts::research_discovery_birth::INDEX;
use tofu_research::research::{
    published_resume::prepare_atomic_publication,
    records_action::{direction_read_candidates, research_direction_hash},
};

pub(super) enum Error {
    Missing,
    Unconfirmed,
    Integrity,
    Storage(RouteStorageError),
}

pub(super) async fn resolve(
    routes: &NativeRoutes,
    owner: i64,
    direction: &str,
    lang: &str,
) -> Result<Value, Error> {
    let owner_id = u64::try_from(owner).map_err(|_| Error::Integrity)?;
    let mut publication = None;
    for (hash, _) in direction_read_candidates(direction) {
        let payload = json!({"user_id":owner,"paper_hash":hash,"lang":lang});
        let payload = payload.as_object().ok_or(Error::Integrity)?;
        let rows = routes
            .query("research.artifacts.get", payload.clone())
            .await
            .map_err(Error::Storage)?;
        let rows = rows.as_array().ok_or(Error::Integrity)?;
        if !rows.is_empty() {
            publication = Some((hash, rows.clone()));
            break;
        }
    }
    let (hash, artifacts) = publication.ok_or(Error::Missing)?;
    let (first, second) = match artifacts.as_slice() {
        [first, second] => (first, second),
        _ => return Err(Error::Unconfirmed),
    };
    let direction = first["meta"]["direction"]
        .as_str()
        .filter(|direction| second["meta"]["direction"].as_str() == Some(*direction))
        .filter(|direction| research_direction_hash(&json!(direction)) == hash)
        .ok_or(Error::Unconfirmed)?;
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut source = None;
    loop {
        // The existing record list page size is a transport choice. Walk the
        // entire owner index so a duplicate on a later page cannot be missed.
        let listing = json!({"namespace":INDEX,"prefix":prefix,"after_key":after});
        let page = routes
            .query(
                "record.list",
                listing.as_object().ok_or(Error::Integrity)?.clone(),
            )
            .await
            .map_err(Error::Storage)?;
        let page = page.as_array().ok_or(Error::Integrity)?;
        if page.is_empty() {
            break;
        }
        for indexed in page {
            let key = indexed["key"]
                .as_str()
                .filter(|key| key.starts_with(&prefix) && *key > after.as_str())
                .ok_or(Error::Integrity)?;
            after = key.to_owned();
            let index = &indexed["value"];
            if index["direction"].as_str() != Some(direction)
                || index["lang"].as_str() != Some(lang)
                || !matches!(index["status"].as_str(), Some("done" | "degraded"))
            {
                continue;
            }
            let task = index["task_id"]
                .as_str()
                .filter(|task| valid_task_id(task))
                .ok_or(Error::Integrity)?;
            let lookup = json!({"namespace":RUNS_NAMESPACE,"key":format!("{owner}:{task}")});
            let row = routes
                .query(
                    "record.get",
                    lookup.as_object().ok_or(Error::Integrity)?.clone(),
                )
                .await
                .map_err(Error::Storage)?;
            let run = &row["value"];
            if run["published_resume_v1"] != true
                || run["schema_version"] != 1
                || run["task_id"].as_str() != Some(task)
                || run["direction"].as_str() != Some(direction)
                || run["lang"].as_str() != Some(lang)
                || run["status"] != index["status"]
                || index_key(owner_id, task, run).as_deref() != Some(key)
            {
                continue;
            }
            let Ok(expected) = prepare_atomic_publication(run, owner_id, 0) else {
                continue;
            };
            if run["checkpoint"]["stages"]["publish"] != expected.checkpoint
                || run["result"] != expected.result
            {
                continue;
            }
            let pair = expected.artifacts.as_array().ok_or(Error::Integrity)?;
            let matched = pair.len() == artifacts.len()
                && pair.iter().all(|expected| {
                    artifacts
                        .iter()
                        .filter(|persisted| {
                            ["lang_key", "report", "meta"]
                                .into_iter()
                                .all(|field| persisted[field] == expected[field])
                        })
                        .count()
                        == 1
                });
            if matched && source.replace(row).is_some() {
                return Err(Error::Unconfirmed);
            }
        }
    }
    source.ok_or(Error::Unconfirmed)
}
