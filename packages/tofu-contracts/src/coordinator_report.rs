//! Scoped SQLite transport for acknowledging an existing Coordinator report.
//! The report head remains the authority and the update advances only its read pointer.

use serde_json::{Map, Value};
use std::sync::OnceLock;

fn reporting() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    &CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/project_coordination_v1.schema.json"
        ))
        .expect("project coordination contract")
    })["reporting"]
}

pub fn head_namespace() -> &'static str {
    reporting()["headNamespace"]
        .as_str()
        .expect("report head namespace")
}

pub fn mark_read_flag() -> &'static str {
    reporting()["markReadFlag"]
        .as_str()
        .expect("report read flag")
}

pub fn owned_read_update(
    owner: u64,
    payload: &Map<String, Value>,
    digest: impl FnOnce(&str) -> String,
) -> bool {
    let Some(head) = payload.get("value").filter(|value| value.is_object()) else {
        return false;
    };
    let scope = &head["scope"];
    let Some(project) = scope["projectPath"]
        .as_str()
        .filter(|path| !path.is_empty())
    else {
        return false;
    };
    let json_path = serde_json::to_string(project).expect("serialize project path");
    let key = format!("{owner}:{}", digest(&json_path));
    let latest = &head["latest"];
    payload.get("namespace").and_then(Value::as_str) == Some(head_namespace())
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("tenant_id").is_none_or(|tenant| tenant == "")
        && payload.get("key").and_then(Value::as_str) == Some(key.as_str())
        && payload
            .get("expected_version")
            .and_then(Value::as_u64)
            .is_some_and(|version| version > 0)
        && scope["owner"].as_u64() == Some(owner)
        && scope["bindingRevision"]
            .as_u64()
            .is_some_and(|revision| revision > 0)
        && scope["coordinatorId"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
        && latest["turnId"].as_str().is_some_and(|id| !id.is_empty())
        && latest["ordinal"].as_u64().is_some()
        && head["readOrdinal"] == latest["ordinal"]
}

pub fn advances_read_pointer(current: &Value, proposed: &Value) -> bool {
    let (Some(current), Some(proposed)) = (current.as_object(), proposed.as_object()) else {
        return false;
    };
    let prior = current.get("readOrdinal").and_then(Value::as_i64);
    let next = proposed.get("readOrdinal").and_then(Value::as_i64);
    prior.zip(next).is_some_and(|(prior, next)| prior < next)
        && current.len() == proposed.len()
        && current
            .iter()
            .all(|(field, value)| field == "readOrdinal" || proposed.get(field) == Some(value))
}
