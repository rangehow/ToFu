//! Canonical scheduler contract constants and structured RPC error types.

use serde_json::{json, Value};

pub const DUE_CLAIM_INTERVAL_SECONDS: i64 = 55;
pub const TIMER_LIVE_CAPACITY: i64 = 0;

pub const SCHEDULABLE_TASK_TYPES: [&str; 4] = ["command", "python", "prompt", "agent"];
pub const CODE_EXEC_TASK_TYPES: [&str; 2] = ["command", "python"];
pub const TOOL_UPDATABLE_FIELDS: [&str; 6] = [
    "name",
    "schedule",
    "command",
    "task_type",
    "description",
    "max_runtime",
];

pub const PROJECT_WAKE_TYPE: &str = "project_wake";
pub const ROLE_CODE_TASK_TYPES: [&str; 2] = ["command", "python"];
pub const ROLE_CREATE_TASK_TYPES: [&str; 4] = ["project_wake", "prompt", "command", "python"];
pub const ROLE_SCHEDULER_TOOL_NAMES: [&str; 3] =
    ["schedule_create", "schedule_list", "schedule_manage"];
pub const CREATOR_GRANT_KEY: &str = "creatorGrant";
pub const OWNER_PAUSE_KEY: &str = "ownerPaused";
pub const ROLE_MANAGE_ACTIONS: [&str; 6] = ["disable", "enable", "delete", "run", "update", "log"];
pub const ROLE_UPDATABLE_FIELDS: [&str; 3] = ["name", "schedule", "description"];
pub const DELEGATED_MANAGE_ACTIONS: [&str; 2] = ["disable", "enable"];

pub const BUILTIN_TASK_TYPES: [&str; 8] = [
    "optimizer",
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

pub const CONTINUATION_TOOL_CHOICES: [&str; 10] = [
    "projectPath",
    "searchMode",
    "fetchEnabled",
    "codeExecEnabled",
    "browserEnabled",
    "browserClientId",
    "imageGenEnabled",
    "memoryEnabled",
    "autoTranslate",
    "uiLang",
];

pub const CONTINUATION_POLICY_KEYS: [&str; 21] = [
    "model",
    "preset",
    "modelRef",
    "preferredProviderId",
    "routing",
    "thinkingDepth",
    "thinkingEnabled",
    "maxTokens",
    "temperature",
    "systemPrompt",
    "systemPromptMode",
    "systemPromptBlocks",
    "chatMode",
    "delegateMode",
    "schedulerEnabled",
    "projectPaths",
    "readOnlyPaths",
    "tools",
    "cache",
    "responses",
    "compaction",
];

pub const PREFERENCE_BLOCKS: [&str; 4] = ["tools", "cache", "responses", "compaction"];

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
