//! Scope and immutable input identity for one native Daily Optimizer run.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const NAMESPACE: &str = "optimizer.run.v1";
pub const SQLITE_SCOPE: &str = "_nativeOptimizerRunOwner";
pub const DEFAULT_WINDOW_HOURS: u16 = 24;
pub const MAX_WINDOW_HOURS: u16 = 336;
pub const DAILY_OPTIMIZER_KEY: &str = "daily-optimizer";
pub const BUILTIN_FIELD: &str = "native_optimizer_builtin";
pub const DAILY_OPTIMIZER_COMMAND: &str = "optimizer.run";
pub const DAILY_OPTIMIZER_TASK_TYPE: &str = "optimizer";

pub fn builtin_ensure(payload: &Map<String, Value>) -> bool {
    payload.get(BUILTIN_FIELD).and_then(Value::as_bool) == Some(true)
        && payload.get("system_key").and_then(Value::as_str) == Some(DAILY_OPTIMIZER_KEY)
        && payload.get("command").and_then(Value::as_str) == Some(DAILY_OPTIMIZER_COMMAND)
        && payload.get("task_type").and_then(Value::as_str) == Some(DAILY_OPTIMIZER_TASK_TYPE)
        && payload.get("reconcile_enabled").and_then(Value::as_bool) == Some(false)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunScope {
    pub owner: u64,
    pub tenant: String,
    pub account: String,
    pub request_digest: String,
    pub window_hours: u16,
    pub dry_run: bool,
}

impl RunScope {
    pub fn valid(&self) -> bool {
        self.owner > 0
            && valid_digest(&self.request_digest)
            && (1..=MAX_WINDOW_HOURS).contains(&self.window_hours)
    }

    pub fn key(&self) -> Option<String> {
        self.valid()
            .then(|| format!("{}:{}", self.owner, self.request_digest))
    }
}

/// Fail closed on a different owner, namespace or selector. The bound authority
/// supplies the storage tenant independently of the HTTP principal's label.
pub fn owns_record(owner: u64, operation: &str, payload: &Map<String, Value>) -> bool {
    owns_record_fields(owner, operation, payload, 0)
}

pub fn owns_sqlite_record(operation: &str, payload: &Map<String, Value>) -> bool {
    let Some(owner) = payload.get(SQLITE_SCOPE).and_then(Value::as_u64) else {
        return false;
    };
    payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && (operation == "record.get"
            || payload
                .get("value")
                .and_then(|value| value["scope"]["tenant"].as_str())
                == Some(""))
        && owns_record_fields(owner, operation, payload, 1)
}

fn owns_record_fields(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
    transport_fields: usize,
) -> bool {
    let text = |field| payload.get(field).and_then(Value::as_str);
    let Some(key) = text("key") else { return false };
    if owner == 0
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || text("namespace") != Some(NAMESPACE)
        || !key
            .strip_prefix(&format!("{owner}:"))
            .is_some_and(valid_digest)
    {
        return false;
    }
    match operation {
        "record.get" => payload.len() == 3 + transport_fields,
        "record.put" => {
            if payload.len() != 5 + transport_fields
                || payload
                    .get("expected_version")
                    .and_then(Value::as_u64)
                    .is_none()
            {
                return false;
            }
            let scope = payload.get("value").and_then(|run| run.get("scope"));
            let scope = scope.and_then(|value| RunScope::deserialize(value).ok());
            scope.is_some_and(|scope| scope.key().as_deref() == Some(key))
        }
        _ => false,
    }
}

/// Proposals issued by the native Optimizer use a run digest and sequence index.
pub fn native_proposal_id(id: &str) -> bool {
    id.strip_prefix("native-")
        .and_then(|identity| identity.split_once('-'))
        .is_some_and(|(digest, index)| {
            valid_digest(digest)
                && index
                    .parse::<usize>()
                    .is_ok_and(|number| number.to_string() == index)
        })
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn optimizer_run_identity_is_exactly_owned_and_revision_bound() {
        let scope = RunScope {
            owner: 17,
            tenant: "production".into(),
            account: "owner-wallet".into(),
            request_digest: "a".repeat(64),
            window_hours: 24,
            dry_run: false,
        };
        let key = scope.key().unwrap();
        let read = json!({"namespace":NAMESPACE,"key":key,"user_id":17});
        assert!(owns_record(17, "record.get", read.as_object().unwrap()));
        assert!(!owns_record(18, "record.get", read.as_object().unwrap()));
        let mut unsafe_read = read.clone();
        unsafe_read["user_id"] = json!(18);
        assert!(!owns_record(
            17,
            "record.get",
            unsafe_read.as_object().unwrap()
        ));
        assert!(!owns_record(17, "record.delete", read.as_object().unwrap()));
        let mut write = json!({"namespace":NAMESPACE,"key":key,"user_id":17,"expected_version":0,"value":{"scope":scope}});
        assert!(owns_record(17, "record.put", write.as_object().unwrap()));
        write["value"]["scope"]["request_digest"] = json!("b".repeat(64));
        assert!(!owns_record(17, "record.put", write.as_object().unwrap()));
        write["value"]["scope"]["request_digest"] = json!("a".repeat(64));
        write["expected_version"] = json!("unconditional");
        assert!(!owns_record(17, "record.put", write.as_object().unwrap()));
    }
}
