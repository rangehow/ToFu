//! Pure-Rust config-dict mutations for `block_search_domain` apply / revert,
//! including schema-1 pre-split `skip_domains` lift and schema-2 migration.

use crate::error::{StudioError, StudioResult};
use crate::util::req_str;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

const SKIP_DOMAINS_SCHEMA_KEY: &str = "skip_domains_schema";
const SKIP_DOMAINS_SCHEMA: i64 = 2;

const SCHEMA_1_SEEDED_HOSTS: [&str; 9] = [
    "youtube.com",
    "youtu.be",
    "twitter.com",
    "x.com",
    "facebook.com",
    "instagram.com",
    "tiktok.com",
    "linkedin.com",
    "discord.com",
];

fn saved_list(search_cfg: &Map<String, Value>, key: &str) -> BTreeSet<String> {
    let Some(entries) = search_cfg.get(key).and_then(Value::as_array) else {
        return BTreeSet::new();
    };
    entries
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

fn saved_skip_domains(search_cfg: &Map<String, Value>) -> BTreeSet<String> {
    let mut entries = saved_list(search_cfg, "skip_domains");
    let is_v2 = matches!(
        search_cfg.get(SKIP_DOMAINS_SCHEMA_KEY),
        Some(Value::Number(n)) if n.as_i64() == Some(SKIP_DOMAINS_SCHEMA)
    );
    if !entries.is_empty() && !is_v2 {
        for seeded in SCHEMA_1_SEEDED_HOSTS {
            entries.remove(seeded);
        }
    }
    entries
}

pub fn op_block_domain_mutate_apply(payload: &Value) -> StudioResult<Value> {
    let domain = req_str(payload, "domain")?;
    let mut data = payload.get("data").cloned().unwrap_or(Value::Null);
    let Some(root) = data.as_object_mut() else {
        return Err(StudioError::json_store_read_error(
            "server_config.json is not a JSON object",
        ));
    };

    if !root.get("search").is_some_and(Value::is_object) {
        root.insert("search".into(), Value::Object(Map::new()));
    }
    let search_cfg = root
        .get_mut("search")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| StudioError::runtime_error("failed to access search config object"))?;

    let mut current = saved_list(search_cfg, "fetch_skip_domains");
    let already_present = current.contains(domain);
    current.insert(domain.to_string());
    let size = current.len();
    search_cfg.insert(
        "fetch_skip_domains".into(),
        Value::Array(current.into_iter().map(Value::String).collect()),
    );

    Ok(json!({
        "data": data,
        "size": size,
        "already_present": already_present,
    }))
}

pub fn op_block_domain_mutate_revert(payload: &Value) -> StudioResult<Value> {
    let domain = req_str(payload, "domain")?;
    let mut data = payload.get("data").cloned().unwrap_or(Value::Null);
    let Some(root) = data.as_object_mut() else {
        return Err(StudioError::json_store_read_error(
            "server_config.json is not a JSON object",
        ));
    };

    let Some(search_cfg) = root.get_mut("search").and_then(Value::as_object_mut) else {
        return Ok(json!({
            "changed": false,
            "data": Value::Null,
            "size": 0,
        }));
    };

    let mut skips = saved_list(search_cfg, "fetch_skip_domains");
    let mut bans = saved_skip_domains(search_cfg);
    if !skips.contains(domain) && !bans.contains(domain) {
        return Ok(json!({
            "changed": false,
            "data": Value::Null,
            "size": 0,
        }));
    }

    if skips.remove(domain) {
        search_cfg.insert(
            "fetch_skip_domains".into(),
            Value::Array(skips.into_iter().map(Value::String).collect()),
        );
    }
    if bans.remove(domain) {
        search_cfg.insert(
            "skip_domains".into(),
            Value::Array(bans.into_iter().map(Value::String).collect()),
        );
        search_cfg.insert(
            SKIP_DOMAINS_SCHEMA_KEY.into(),
            Value::from(SKIP_DOMAINS_SCHEMA),
        );
    }
    let size = search_cfg
        .get("fetch_skip_domains")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    Ok(json!({
        "changed": true,
        "data": data,
        "size": size,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_and_revert_roundtrip() {
        let initial = json!({
            "search": {
                "skip_domains": ["spam.example"],
                "skip_domains_schema": 2,
            }
        });
        let applied = op_block_domain_mutate_apply(&json!({
            "data": initial,
            "domain": "junk.example",
        }))
        .unwrap();
        assert_eq!(applied["size"], 1);
        assert_eq!(applied["already_present"], false);
        assert_eq!(
            applied["data"]["search"]["fetch_skip_domains"],
            json!(["junk.example"])
        );
        assert_eq!(
            applied["data"]["search"]["skip_domains"],
            json!(["spam.example"])
        );

        let reverted = op_block_domain_mutate_revert(&json!({
            "data": applied["data"],
            "domain": "junk.example",
        }))
        .unwrap();
        assert_eq!(reverted["changed"], true);
        assert_eq!(reverted["size"], 0);
        assert_eq!(reverted["data"]["search"]["fetch_skip_domains"], json!([]));
        assert_eq!(
            reverted["data"]["search"]["skip_domains"],
            json!(["spam.example"])
        );
    }

    #[test]
    fn test_revert_lifts_schema_1_ban_and_migrates_to_schema_2() {
        let legacy = json!({
            "search": {
                "skip_domains": ["tiktok.com", "youtube.com", "junk.example", "spam.example"]
            }
        });
        let reverted = op_block_domain_mutate_revert(&json!({
            "data": legacy,
            "domain": "junk.example",
        }))
        .unwrap();
        assert_eq!(reverted["changed"], true);
        assert_eq!(
            reverted["data"]["search"]["skip_domains"],
            json!(["spam.example"])
        );
        assert_eq!(reverted["data"]["search"]["skip_domains_schema"], 2);
    }

    #[test]
    fn test_non_object_raises_json_store_read_error() {
        let err = op_block_domain_mutate_apply(&json!({
            "data": [],
            "domain": "x.example",
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "JsonStoreReadError");
    }
}
