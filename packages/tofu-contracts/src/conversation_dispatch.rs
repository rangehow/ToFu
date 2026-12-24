//! Identify conversations reserved for their declared execution owner.

use serde_json::{Map, Value};

/// The `turn.create_pair` `dispatch_mode` that makes the conversation executor
/// claim the Turn's attempt. Every producer that sends `dispatch_worker: true`
/// must pair it with this exact wire value; `tofu-db` refuses a dispatching
/// Turn that names any other mode, so the literal lives here once instead of
/// being re-typed at each producer.
pub const CONVERSATION_EXECUTOR_DISPATCH_MODE: &str = "conversation_executor";
pub const PLANNER_DISPATCH_MODE: &str = "managed_planner_executor";
pub const PLANNER_JOB_KIND: &str = "conversation-planner";
pub const PLANNER_JOB_CONTRACT: &str = "tofu.conversation-planner-job/v1";
pub const CONVERSATION_JOB_KIND: &str = "conversation-attempt";
pub const CONVERSATION_JOB_CONTRACT: &str = "tofu.conversation-attempt-job/v1";
pub const USAGE_RECOVERY_CONFIRMATION_FIELD: &str = "usageRecovery";
pub const OWNER_SCOPED_SETTLED_EDIT_CAPABILITY: &str = "ownerScopedSettledTurnEdit";
pub const OWNER_SCOPED_TURN_RECOVERY_CAPABILITY: &str = "ownerScopedTurnRecovery";

/// A projection edit must preserve the confirmation committed when the Turn was created.
pub fn retain_usage_recovery_confirmation(
    previous: &Map<String, Value>,
    updated: &mut Map<String, Value>,
) {
    match previous.get(USAGE_RECOVERY_CONFIRMATION_FIELD) {
        Some(confirmation) => {
            updated.insert(
                USAGE_RECOVERY_CONFIRMATION_FIELD.into(),
                confirmation.clone(),
            );
        }
        None => {
            updated.remove(USAGE_RECOVERY_CONFIRMATION_FIELD);
        }
    }
}

/// Resolve the dispatch mode a dispatching Turn ends up with.
///
/// `dispatch_worker: true` is a request to run the Turn's attempt, and
/// [`CONVERSATION_EXECUTOR_DISPATCH_MODE`] is the only mode that may dispatch,
/// so an unspecified mode (`""`/absent — what every engine build before the
/// 2026-12-10 pairing fix sent) resolves to executor dispatch instead of
/// turning the whole delegation channel into a non-retryable protocol error.
/// Any other stated mode is returned unchanged so callers keep refusing it.
pub fn resolved_dispatch_mode(stated: &str, dispatch_worker: bool) -> &str {
    if stated.is_empty() && dispatch_worker {
        CONVERSATION_EXECUTOR_DISPATCH_MODE
    } else {
        stated
    }
}

pub fn managed_planner(plan_mode: &Value, actor: &str, kind: &str) -> bool {
    plan_mode == &Value::Bool(true) && actor == "planner" && kind == "plan"
}

/// The durable Turn actor determines the worker kind, including on retries.
pub fn attempt_job_kind(actor: &str) -> (&'static str, &'static str) {
    if actor == "planner" {
        (PLANNER_JOB_KIND, PLANNER_JOB_CONTRACT)
    } else {
        (CONVERSATION_JOB_KIND, CONVERSATION_JOB_CONTRACT)
    }
}

pub fn is_conversation_job(kind: &str) -> bool {
    matches!(kind, CONVERSATION_JOB_KIND | PLANNER_JOB_KIND)
}

pub fn meaningful(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Array(items) => !items.is_empty(),
        _ => true,
    }
}

pub fn protected(conversation_id: &str, settings: &Map<String, Value>) -> bool {
    if ["coordinator-", "worker-"]
        .iter()
        .any(|prefix| conversation_id.starts_with(prefix))
    {
        return true;
    }
    [
        "projectPath",
        "projectPaths",
        "readOnlyPaths",
        "project_remote",
        "projectRole",
        "conversationRole",
        "workerBinding",
        "workerId",
        "coordinatorId",
        "autopilotEnabled",
        "activeFlow",
        "flowId",
        "flowBuiltin",
        "autopilot",
        "delegateMode",
        "imageGenMode",
        "planMode",
    ]
    .iter()
    .any(|key| settings.get(*key).is_some_and(meaningful))
        || settings.keys().any(|key| {
            key.starts_with("_project")
                || key.starts_with("_worker")
                || key.starts_with("_coordinator")
        })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn dispatch_mode_resolution_promotes_only_empty_dispatching_turns_and_preserves_stated_modes() {
        // Unspecified mode with dispatch_worker=true resolves to executor dispatch.
        assert_eq!(
            resolved_dispatch_mode("", true),
            CONVERSATION_EXECUTOR_DISPATCH_MODE
        );
        // Non-dispatching Turn with unspecified mode remains empty.
        assert_eq!(resolved_dispatch_mode("", false), "");
        // Explicit executor mode is preserved for both dispatch flags.
        assert_eq!(
            resolved_dispatch_mode(CONVERSATION_EXECUTOR_DISPATCH_MODE, true),
            CONVERSATION_EXECUTOR_DISPATCH_MODE
        );
        assert_eq!(
            resolved_dispatch_mode(CONVERSATION_EXECUTOR_DISPATCH_MODE, false),
            CONVERSATION_EXECUTOR_DISPATCH_MODE
        );
        // Explicit planner or foreign modes are never silently rewritten so admission rejects them.
        assert_eq!(
            resolved_dispatch_mode(PLANNER_DISPATCH_MODE, true),
            PLANNER_DISPATCH_MODE
        );
        assert_eq!(resolved_dispatch_mode("worker_queue", true), "worker_queue");
        assert_eq!(
            resolved_dispatch_mode("  ", true),
            "  ",
            "whitespace-only stated mode is preserved for explicit admission refusal"
        );
    }

    #[test]
    fn planner_and_conversation_job_classification_tracks_actor_and_kind() {
        assert!(managed_planner(&json!(true), "planner", "plan"));
        assert!(!managed_planner(&json!(false), "planner", "plan"));
        assert!(!managed_planner(&json!("true"), "planner", "plan"));
        assert!(!managed_planner(&json!(true), "assistant", "plan"));
        assert!(!managed_planner(&json!(true), "planner", "chat"));

        assert_eq!(
            attempt_job_kind("planner"),
            (PLANNER_JOB_KIND, PLANNER_JOB_CONTRACT)
        );
        for other_actor in ["", "assistant", "human", "worker"] {
            assert_eq!(
                attempt_job_kind(other_actor),
                (CONVERSATION_JOB_KIND, CONVERSATION_JOB_CONTRACT),
                "actor {other_actor:?}"
            );
        }

        assert!(is_conversation_job(CONVERSATION_JOB_KIND));
        assert!(is_conversation_job(PLANNER_JOB_KIND));
        assert!(!is_conversation_job("timer-poll"));
        assert!(!is_conversation_job(""));
    }

    #[test]
    fn meaningful_and_protected_identify_reserved_conversations_accurately() {
        assert!(!meaningful(&json!(null)));
        assert!(!meaningful(&json!(false)));
        assert!(!meaningful(&json!("")));
        assert!(!meaningful(&json!("   \t\n")));
        assert!(!meaningful(&json!({})));
        assert!(!meaningful(&json!([])));
        assert!(meaningful(&json!(true)));
        assert!(meaningful(&json!(0)));
        assert!(meaningful(&json!("x")));
        assert!(meaningful(&json!({"k": 1})));
        assert!(meaningful(&json!([1])));

        let empty = Map::new();
        assert!(!protected("conv-plain", &empty));
        assert!(protected("coordinator-abc", &empty));
        assert!(protected("worker-123", &empty));

        // Empty/false/blank reserved keys do not falsely mark a plain conversation protected.
        let benign = json!({
            "projectPath": "   ",
            "projectPaths": [],
            "autopilot": false,
            "planMode": null,
            "workerBinding": {},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(!protected("conv-plain", &benign));

        // Each meaningful reserved key or private prefix marks the conversation protected.
        for (key, value) in [
            ("projectPath", json!("/repo")),
            ("planMode", json!(true)),
            ("activeFlow", json!("flow-1")),
            ("_projectBinding", json!(null)),
            ("_workerLease", json!(false)),
            ("_coordinatorScope", json!("")),
        ] {
            let mut settings = Map::new();
            settings.insert(key.into(), value);
            assert!(
                protected("conv-plain", &settings),
                "key {key} should protect conversation"
            );
        }
    }

    #[test]
    fn retain_usage_recovery_confirmation_preserves_or_strips_the_committed_marker() {
        let prev_with = json!({
            USAGE_RECOVERY_CONFIRMATION_FIELD: {"confirmed": true, "tokens": 42}
        })
        .as_object()
        .unwrap()
        .clone();
        let mut updated = json!({
            USAGE_RECOVERY_CONFIRMATION_FIELD: {"tampered": true},
            "content": "edited"
        })
        .as_object()
        .unwrap()
        .clone();
        retain_usage_recovery_confirmation(&prev_with, &mut updated);
        assert_eq!(
            updated[USAGE_RECOVERY_CONFIRMATION_FIELD],
            json!({"confirmed": true, "tokens": 42})
        );
        assert_eq!(updated["content"], "edited");

        let prev_without = Map::new();
        retain_usage_recovery_confirmation(&prev_without, &mut updated);
        assert!(
            !updated.contains_key(USAGE_RECOVERY_CONFIRMATION_FIELD),
            "forged marker must be stripped when absent in previous projection"
        );
    }
}
