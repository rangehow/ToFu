//! Canonical scheduler contract constants and structured RPC error types.

use serde_json::{json, Value};

pub const DUE_CLAIM_INTERVAL_SECONDS: i64 = 55;
pub const TIMER_LIVE_CAPACITY: i64 = 0;

/// Schedulable task types recognized across contract boundaries.
///
/// The `"python"` task type was retired with the Python backend.
pub const SCHEDULABLE_TASK_TYPES: [&str; 3] = ["command", "prompt", "agent"];
pub const CODE_EXEC_TASK_TYPES: [&str; 1] = ["command"];
pub const TOOL_UPDATABLE_FIELDS: [&str; 6] = [
    "name",
    "schedule",
    "command",
    "task_type",
    "description",
    "max_runtime",
];

pub const PROJECT_WAKE_TYPE: &str = "project_wake";
pub const ROLE_CODE_TASK_TYPES: [&str; 1] = ["command"];
pub const ROLE_CREATE_TASK_TYPES: [&str; 3] = ["project_wake", "prompt", "command"];
pub const ROLE_SCHEDULER_TOOL_NAMES: [&str; 3] =
    ["schedule_create", "schedule_list", "schedule_manage"];
pub const CREATOR_GRANT_KEY: &str = "creatorGrant";
pub const OWNER_PAUSE_KEY: &str = "ownerPaused";
pub const ROLE_MANAGE_ACTIONS: [&str; 6] = ["disable", "enable", "delete", "run", "update", "log"];
pub const ROLE_UPDATABLE_FIELDS: [&str; 3] = ["name", "schedule", "description"];
pub const DELEGATED_MANAGE_ACTIONS: [&str; 2] = ["disable", "enable"];

pub const BUILTIN_TASK_TYPES: [&str; 7] = [
    "storage_backup",
    "provider_probe_daily",
    "model_intelligence_daily",
    "daily_report_backfill",
    "reserve_reclaim",
    "proactive_digest",
    "proactive_quiet_release",
];
pub const SERVICE_TASK_TYPES: [&str; 2] = ["router_watchdog_review", "coordinator_commitment_due"];
pub const ROLES: [&str; 4] = ["owner", "worker", "coordinator", "router"];
pub const GRANT_VERSION: i64 = 1;
pub const CREATOR_ROLES: [&str; 3] = ["worker", "coordinator", "router"];

pub const DEFAULT_PROMOTION_STREAK: i64 = 3;
pub const DEFAULT_FALLBACK_STREAK: i64 = 3;

pub use tofu_contracts::continuation_policy::{
    CONTINUATION_POLICY_KEYS, CONTINUATION_TOOL_CHOICES, PREFERENCE_BLOCKS,
};

/// Structured error returned by pure-Rust RPC operations so callers can map
/// errors to exact domain exception types (`ValueError`, `TypeError`,
/// `KeyError`, `RuntimeError`, `PermissionError`, `SchedulerRefused`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcError {
    pub error_type: &'static str,
    pub message: String,
    pub code: Option<String>,
}

impl RpcError {
    pub fn value(message: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError",
            message: message.into(),
            code: None,
        }
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self {
            error_type: "TypeError",
            message: message.into(),
            code: None,
        }
    }

    pub fn key_error(message: impl Into<String>) -> Self {
        Self {
            error_type: "KeyError",
            message: message.into(),
            code: None,
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            error_type: "RuntimeError",
            message: message.into(),
            code: None,
        }
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self {
            error_type: "PermissionError",
            message: message.into(),
            code: None,
        }
    }

    pub fn attribute(message: impl Into<String>) -> Self {
        Self {
            error_type: "AttributeError",
            message: message.into(),
            code: None,
        }
    }

    pub fn refused(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: "SchedulerRefused",
            message: message.into(),
            code: Some(code.into()),
        }
    }

    pub fn json_decode(message: impl Into<String>) -> Self {
        Self {
            error_type: "JSONDecodeError",
            message: message.into(),
            code: None,
        }
    }

    pub fn to_error_json(&self, id: Option<&Value>) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert("error_type".into(), Value::String(self.error_type.into()));
        if let Some(code) = &self.code {
            obj.insert("code".into(), Value::String(code.clone()));
        }
        if let Some(id_val) = id {
            obj.insert("id".into(), id_val.clone());
        }
        Value::Object(obj)
    }
}

impl From<String> for RpcError {
    fn from(message: String) -> Self {
        Self::value(message)
    }
}

impl From<&str> for RpcError {
    fn from(message: &str) -> Self {
        Self::value(message)
    }
}

pub fn contract_snapshot() -> Value {
    json!({
        "DUE_CLAIM_INTERVAL_SECONDS": DUE_CLAIM_INTERVAL_SECONDS,
        "TIMER_LIVE_CAPACITY": TIMER_LIVE_CAPACITY,
        "SCHEDULABLE_TASK_TYPES": SCHEDULABLE_TASK_TYPES,
        "CODE_EXEC_TASK_TYPES": CODE_EXEC_TASK_TYPES,
        "TOOL_UPDATABLE_FIELDS": TOOL_UPDATABLE_FIELDS,
        "PROJECT_WAKE_TYPE": PROJECT_WAKE_TYPE,
        "ROLE_CODE_TASK_TYPES": ROLE_CODE_TASK_TYPES,
        "ROLE_CREATE_TASK_TYPES": ROLE_CREATE_TASK_TYPES,
        "ROLE_SCHEDULER_TOOL_NAMES": ROLE_SCHEDULER_TOOL_NAMES,
        "CREATOR_GRANT_KEY": CREATOR_GRANT_KEY,
        "OWNER_PAUSE_KEY": OWNER_PAUSE_KEY,
        "ROLE_MANAGE_ACTIONS": ROLE_MANAGE_ACTIONS,
        "ROLE_UPDATABLE_FIELDS": ROLE_UPDATABLE_FIELDS,
        "DELEGATED_MANAGE_ACTIONS": DELEGATED_MANAGE_ACTIONS,
        "BUILTIN_TASK_TYPES": BUILTIN_TASK_TYPES,
        "SERVICE_TASK_TYPES": SERVICE_TASK_TYPES,
        "ROLES": ROLES,
        "GRANT_VERSION": GRANT_VERSION,
        "CREATOR_ROLES": CREATOR_ROLES,
        "DEFAULT_PROMOTION_STREAK": DEFAULT_PROMOTION_STREAK,
        "DEFAULT_FALLBACK_STREAK": DEFAULT_FALLBACK_STREAK,
        "CONTINUATION_TOOL_CHOICES": CONTINUATION_TOOL_CHOICES,
        "CONTINUATION_POLICY_KEYS": CONTINUATION_POLICY_KEYS,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn rpc_error_constructors_and_conversions_serialize_exact_envelopes() {
        let cases = [
            (RpcError::value("bad value"), "ValueError", "bad value"),
            (RpcError::type_error("bad type"), "TypeError", "bad type"),
            (RpcError::key_error("missing"), "KeyError", "missing"),
            (RpcError::runtime("io failed"), "RuntimeError", "io failed"),
            (RpcError::permission("denied"), "PermissionError", "denied"),
            (RpcError::attribute("no attr"), "AttributeError", "no attr"),
            (
                RpcError::json_decode("unexpected eof"),
                "JSONDecodeError",
                "unexpected eof",
            ),
            (RpcError::from("from str"), "ValueError", "from str"),
            (
                RpcError::from(String::from("from string")),
                "ValueError",
                "from string",
            ),
        ];

        for (err, expected_type, expected_msg) in cases {
            assert_eq!(err.error_type, expected_type);
            assert_eq!(err.message, expected_msg);
            assert_eq!(err.code, None);

            let without_id = err.to_error_json(None);
            assert_eq!(
                without_id,
                json!({
                    "ok": false,
                    "error": expected_msg,
                    "error_type": expected_type,
                })
            );
            assert!(without_id.get("code").is_none());
            assert!(without_id.get("id").is_none());

            let req_id = json!("req-42");
            let with_id = err.to_error_json(Some(&req_id));
            assert_eq!(
                with_id,
                json!({
                    "ok": false,
                    "error": expected_msg,
                    "error_type": expected_type,
                    "id": "req-42",
                })
            );
        }

        let refused = RpcError::refused("scheduler_out_of_grant", "outside assignment");
        assert_eq!(refused.error_type, "SchedulerRefused");
        assert_eq!(refused.code.as_deref(), Some("scheduler_out_of_grant"));
        let numeric_id = json!(99);
        assert_eq!(
            refused.to_error_json(Some(&numeric_id)),
            json!({
                "ok": false,
                "error": "outside assignment",
                "error_type": "SchedulerRefused",
                "code": "scheduler_out_of_grant",
                "id": 99,
            })
        );
    }

    #[test]
    fn contract_snapshot_preserves_role_and_task_type_boundary_invariants() {
        let snap = contract_snapshot();
        let obj = snap
            .as_object()
            .expect("contract snapshot must be a JSON object");

        let array_set = |key: &str| -> BTreeSet<String> {
            obj.get(key)
                .and_then(Value::as_array)
                .unwrap_or_else(|| panic!("contract key {key} must be a JSON array"))
                .iter()
                .map(|v| {
                    v.as_str()
                        .unwrap_or_else(|| panic!("contract key {key} must contain strings"))
                        .to_owned()
                })
                .collect()
        };

        let schedulable = array_set("SCHEDULABLE_TASK_TYPES");
        let code_exec = array_set("CODE_EXEC_TASK_TYPES");
        let role_create = array_set("ROLE_CREATE_TASK_TYPES");
        let role_code = array_set("ROLE_CODE_TASK_TYPES");
        let builtin = array_set("BUILTIN_TASK_TYPES");
        let service = array_set("SERVICE_TASK_TYPES");
        let roles = array_set("ROLES");
        let creator_roles = array_set("CREATOR_ROLES");
        let manage_actions = array_set("ROLE_MANAGE_ACTIONS");
        let delegated_actions = array_set("DELEGATED_MANAGE_ACTIONS");
        let tool_updatable = array_set("TOOL_UPDATABLE_FIELDS");
        let role_updatable = array_set("ROLE_UPDATABLE_FIELDS");

        // Retired Python execution must never reappear in any task-type vocabulary.
        for vocab in [
            &schedulable,
            &code_exec,
            &role_create,
            &role_code,
            &builtin,
            &service,
        ] {
            assert!(
                !vocab.contains("python"),
                "retired 'python' task type must not appear in contract vocabulary"
            );
        }

        // Code-exec types must remain subsets of schedulable & role-creatable types.
        assert!(code_exec.is_subset(&schedulable));
        assert!(role_code.is_subset(&role_create));
        assert_eq!(code_exec, role_code);

        // Built-in, service, and user-schedulable task types must stay pairwise disjoint.
        assert!(schedulable.is_disjoint(&builtin));
        assert!(schedulable.is_disjoint(&service));
        assert!(builtin.is_disjoint(&service));

        // Delegated actions and role-updatable fields are strict subsets of broader sets.
        assert!(delegated_actions.is_subset(&manage_actions));
        assert_ne!(delegated_actions, manage_actions);
        assert!(role_updatable.is_subset(&tool_updatable));
        assert_ne!(role_updatable, tool_updatable);

        // Creator roles are non-owner roles; owner itself is in ROLES.
        assert!(roles.contains("owner"));
        assert!(!creator_roles.contains("owner"));
        assert!(creator_roles.is_subset(&roles));

        // Numeric policy invariants.
        assert!(obj["DUE_CLAIM_INTERVAL_SECONDS"].as_i64().unwrap() > 0);
        assert_eq!(obj["TIMER_LIVE_CAPACITY"].as_i64().unwrap(), 0);
        assert!(obj["GRANT_VERSION"].as_i64().unwrap() >= 1);
        assert!(obj["DEFAULT_PROMOTION_STREAK"].as_i64().unwrap() >= 1);
        assert!(obj["DEFAULT_FALLBACK_STREAK"].as_i64().unwrap() >= 1);
        assert!(role_create.contains(obj["PROJECT_WAKE_TYPE"].as_str().unwrap()));
        assert_ne!(
            obj["CREATOR_GRANT_KEY"].as_str().unwrap(),
            obj["OWNER_PAUSE_KEY"].as_str().unwrap()
        );
    }
}
