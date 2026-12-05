//! Coordinator report identity and scoped storage writes for acknowledgements and task links.

use serde_json::{Map, Value};
use std::sync::OnceLock;

fn contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/project_coordination_v1.schema.json"
        ))
        .expect("project coordination contract")
    })
}

fn reporting() -> &'static Value {
    &contract()["reporting"]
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

pub fn link_namespace() -> &'static str {
    reporting()["linkNamespace"]
        .as_str()
        .expect("report link namespace")
}

pub fn create_link_flag() -> &'static str {
    reporting()["createLinkFlag"]
        .as_str()
        .expect("report link create flag")
}

pub fn is_report_turn(turn: &Value) -> bool {
    let Some(kind) = turn["kind"]
        .as_str()
        .and_then(|kind| kind.strip_prefix("coordinator_report."))
    else {
        return false;
    };
    turn["actor"] == "assistant"
        && contract()["$defs"]["deliverableItem"]["properties"]["reportKind"]["enum"]
            .as_array()
            .expect("report kinds")
            .iter()
            .any(|value| value == kind)
}

pub fn link_prefix(
    owner: u64,
    project: &str,
    coordinator: &str,
    digest: impl FnOnce(&str) -> String,
) -> String {
    let project = serde_json::to_string(project).expect("serialize project path");
    let coordinator = serde_json::to_string(coordinator).expect("serialize coordinator ID");
    format!(
        "{owner}:{}:",
        digest(&format!("[{project}, {coordinator}]"))
    )
}

fn lower_hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn owned_link_key(owner: u64, key: &str) -> bool {
    key.strip_prefix(&format!("{owner}:"))
        .and_then(|tail| tail.split_once(':'))
        .and_then(|(digest, tail)| {
            tail.rsplit_once(':')
                .map(|(report, task)| (digest, report, task))
        })
        .is_some_and(|(digest, report, task)| {
            lower_hex(digest, 64) && !report.is_empty() && lower_hex(task, 32)
        })
}

pub fn owned_link_create(
    owner: u64,
    payload: &Map<String, Value>,
    digest: impl FnOnce(&str) -> String,
) -> bool {
    let Some(value) = payload.get("value").and_then(Value::as_object) else {
        return false;
    };
    let (Some(project), Some(coordinator), Some(report), Some(task), Some(key)) = (
        value.get("projectPath").and_then(Value::as_str),
        value.get("coordinatorId").and_then(Value::as_str),
        value.get("reportTurnId").and_then(Value::as_str),
        value.get("task").and_then(Value::as_object),
        payload.get("key").and_then(Value::as_str),
    ) else {
        return false;
    };
    let Some(task_key) = task.get("key").and_then(Value::as_str) else {
        return false;
    };
    payload.get("namespace").and_then(Value::as_str) == Some(link_namespace())
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("tenant_id").is_none_or(|tenant| tenant == "")
        && payload.get("expected_version").and_then(Value::as_u64) == Some(0)
        && value.get("owner").and_then(Value::as_u64) == Some(owner)
        && value.get("linkedAt").and_then(Value::as_u64).is_some()
        && value.len() == 6
        && task.len() == 2
        && task
            .get("title")
            .and_then(Value::as_str)
            .is_some_and(|title| !title.is_empty())
        && !project.is_empty()
        && !coordinator.is_empty()
        && owned_link_key(owner, key)
        && key
            == format!(
                "{}{report}:{task_key}",
                link_prefix(owner, project, coordinator, digest)
            )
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
