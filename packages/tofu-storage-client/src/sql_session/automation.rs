//! Admit only owned automation operations through the authenticated SQL session.

use std::sync::OnceLock;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub(super) const CAPABILITY: &str = "ownerScopedAutomationExecution";
pub(super) const TENANT_PROOF: &str = "automation_tenant";

const READABLE_NAMESPACES: &[&str] = &[
    "definition",
    "run",
    "active",
    "history",
    "target",
    "subscription",
    "presentation",
    "skillSource",
];

fn readable_namespace(namespace: &str) -> bool {
    static NAMESPACES: OnceLock<Vec<String>> = OnceLock::new();
    NAMESPACES
        .get_or_init(|| {
            let schema: Value = serde_json::from_str(include_str!(
                "../../../../contracts/automation_storage_v1.schema.json"
            ))
            .expect("automation storage schema");
            READABLE_NAMESPACES
                .iter()
                .map(|name| {
                    schema["x-namespaces"][name]
                        .as_str()
                        .expect("automation namespace")
                        .to_owned()
                })
                .collect()
        })
        .iter()
        .any(|name| name == namespace)
}

pub(super) fn owns_operation(operation: &str, payload: &Map<String, Value>) -> bool {
    operation.starts_with("automation.")
        || (operation.starts_with("record.")
            && payload
                .get("namespace")
                .and_then(Value::as_str)
                .is_some_and(readable_namespace))
}

pub(super) fn operation_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    if !owns_operation(operation, payload)
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
    {
        return None;
    }
    let tenant_field = if operation.starts_with("record.") {
        TENANT_PROOF
    } else {
        "tenant_id"
    };
    let tenant = payload.get(tenant_field)?.as_str()?;
    if tenant.chars().count() > 256 || tenant.contains('\0') {
        return None;
    }
    let digest = format!("{:x}", Sha256::digest(tenant.as_bytes()));
    let prefix = format!("{owner}:{}:", &digest[..32]);
    let owned =
        |key: &str| key.starts_with(&prefix) && key.chars().count() <= 512 && !key.contains('\0');
    let field_owned = |field| {
        payload
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(owned)
    };

    match operation {
        "record.get" if field_owned("key") => Some("query"),
        "record.list"
            if field_owned("prefix")
                && ["after_key", "before_key"].into_iter().all(|field| {
                    payload.get(field).is_none_or(|value| {
                        value
                            .as_str()
                            .is_some_and(|key| key.is_empty() || owned(key))
                    })
                }) =>
        {
            Some("query")
        }
        "automation.definition.update" if field_owned("definition_key") => Some("command"),
        "automation.project.update" => {
            let root = payload.get("root")?.as_str()?;
            // The SQLite session binds an owner and has no configured tenant.
            if !tenant.is_empty()
                || root.contains('\0')
                || !std::path::Path::new(root).is_absolute()
            {
                return None;
            }
            let key = format!("{prefix}project_{:x}", Sha256::digest(root));
            (payload.get("project_key")?.as_str()? == key).then_some("command")
        }
        "automation.skills.source.update" if field_owned("source_key") => Some("command"),
        "automation.run.admit" if field_owned("run_key") && field_owned("definition_key") => {
            Some("command")
        }
        "automation.run.advance" | "automation.run.approve" | "automation.run.cancel"
            if field_owned("run_key") =>
        {
            Some("command")
        }
        "automation.event.settle"
            if payload
                .get("job_id")
                .and_then(Value::as_str)
                .and_then(|id| id.strip_prefix("automation-event:"))
                .is_some_and(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                }) =>
        {
            Some("command")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn automation_transport_preserves_the_owned_tenant_partition() {
        let digest = format!("{:x}", Sha256::digest(b"tenant-a"));
        let prefix = format!("7:{}:", &digest[..32]);
        let mut lookup = json!({
            "user_id":7,"automation_tenant":"tenant-a","namespace":"automation.runs.v1",
            "key":format!("{prefix}run"),
        });
        let check = |owner, operation, value: &Value| {
            operation_kind(owner, operation, value.as_object().unwrap())
        };
        assert_eq!(check(7, "record.get", &lookup), Some("query"));
        assert_eq!(check(8, "record.get", &lookup), None);
        assert_eq!(check(7, "record.put", &lookup), None);
        lookup["automation_tenant"] = json!("tenant-b");
        assert_eq!(check(7, "record.get", &lookup), None);
        lookup["automation_tenant"] = json!("tenant-a");
        lookup["namespace"] = json!("unrelated.v1");
        assert_eq!(check(7, "record.get", &lookup), None);

        let mut list = json!({
            "user_id":7,"automation_tenant":"tenant-a","namespace":"automation.runs.v1",
            "prefix":prefix,"after_key":format!("{prefix}run"),
        });
        assert_eq!(check(7, "record.list", &list), Some("query"));
        list["after_key"] = json!("8:other:run");
        assert_eq!(check(7, "record.list", &list), None);

        let mut admission = json!({
            "user_id":7,"tenant_id":"tenant-a","run_key":format!("{prefix}run"),
            "definition_key":format!("{prefix}definition"),
        });
        assert_eq!(
            check(7, "automation.run.admit", &admission),
            Some("command")
        );
        admission["definition_key"] = json!("8:other:definition");
        assert_eq!(check(7, "automation.run.admit", &admission), None);
    }
}
