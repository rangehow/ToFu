//! Validates and projects owner pause/resume from the transaction's scheduled task.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const OWNER_CONTROL: &str = "owner_control";
pub const OWNER_DELETE: &str = "owner_delete";

pub fn valid_owner_delete(payload: &Map<String, Value>) -> bool {
    payload.len() == 3
        && payload.contains_key("task_id")
        && payload.contains_key("user_id")
        && payload.get(OWNER_DELETE).and_then(Value::as_bool) == Some(true)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerControl {
    pub enabled: bool,
    pub updated_at: String,
}

impl OwnerControl {
    pub fn parse(payload: &Map<String, Value>) -> Option<Self> {
        if payload.len() != 3
            || !payload.contains_key("task_id")
            || !payload.contains_key("user_id")
        {
            return None;
        }
        let control: Self = serde_json::from_value(payload.get(OWNER_CONTROL)?.clone()).ok()?;
        control.valid().then_some(control)
    }

    pub fn valid(&self) -> bool {
        !self.updated_at.trim().is_empty() && self.updated_at.chars().count() <= 64
    }

    pub fn updates(&self, row: &Map<String, Value>) -> Map<String, Value> {
        let mut updates = Map::from_iter([
            ("enabled".to_owned(), json!(i64::from(self.enabled))),
            ("updated_at".to_owned(), json!(self.updated_at)),
        ]);
        if row.get("task_type").and_then(Value::as_str) != Some(PROJECT_WAKE_TYPE)
            && has_project_grant(row)
        {
            let mut config = parse_tools_config_map(row);
            if self.enabled {
                config.remove(OWNER_PAUSE_KEY);
            } else {
                config.insert(OWNER_PAUSE_KEY.to_owned(), Value::Bool(true));
            }
            updates.insert("tools_config".to_owned(), Value::Object(config));
        }
        updates
    }
}

const PROJECT_WAKE_TYPE: &str = "project_wake";
const CREATOR_GRANT_KEY: &str = "creatorGrant";
const OWNER_PAUSE_KEY: &str = "ownerPaused";
const GRANT_VERSION: i64 = 1;
const ROLE_CREATE_TASK_TYPES: [&str; 4] = [PROJECT_WAKE_TYPE, "prompt", "command", "python"];
const CREATOR_ROLES: [&str; 3] = ["worker", "coordinator", "router"];

fn parse_tools_config_map(row: &Map<String, Value>) -> Map<String, Value> {
    match row.get("tools_config") {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(text)) => {
            serde_json::from_str::<Value>(if text.is_empty() { "{}" } else { text })
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        }
        _ => Map::new(),
    }
}

pub fn has_project_grant(row: &Map<String, Value>) -> bool {
    let task_type = row.get("task_type").and_then(Value::as_str).unwrap_or("");
    let grant_val = if task_type == PROJECT_WAKE_TYPE {
        row.get("command")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
    } else if ROLE_CREATE_TASK_TYPES.contains(&task_type) {
        parse_tools_config_map(row).get(CREATOR_GRANT_KEY).cloned()
    } else {
        return false;
    };
    let Some(grant) = grant_val.as_ref().and_then(Value::as_object) else {
        return false;
    };
    let Some(creator) = grant.get("creator").and_then(Value::as_object) else {
        return false;
    };
    let role = creator.get("role").and_then(Value::as_str).unwrap_or("");
    if grant.get("version").and_then(Value::as_i64) != Some(GRANT_VERSION)
        || grant.get("scope").and_then(Value::as_str) != Some("project")
        || !CREATOR_ROLES.contains(&role)
    {
        return false;
    }
    let non_empty_str = |key: &str| {
        grant
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    };
    if !non_empty_str("projectPath")
        || !non_empty_str("coordinatorId")
        || !grant.get("reason").is_some_and(Value::is_string)
    {
        return false;
    }
    if role == "worker"
        && !creator
            .get("assignmentId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant_json(role: &str, assignment_id: Option<&str>) -> Value {
        let mut creator = json!({"role": role});
        if let Some(aid) = assignment_id {
            creator["assignmentId"] = json!(aid);
        }
        json!({
            "version": 1,
            "scope": "project",
            "projectPath": "/repo",
            "coordinatorId": "coord-1",
            "reason": "periodic check",
            "creator": creator,
        })
    }

    #[test]
    fn owner_delete_and_owner_control_parse_enforce_exact_shapes() {
        let del = json!({"task_id": "t1", "user_id": 7, OWNER_DELETE: true})
            .as_object()
            .unwrap()
            .clone();
        assert!(valid_owner_delete(&del));

        let mut del_false = del.clone();
        del_false.insert(OWNER_DELETE.into(), json!(false));
        assert!(!valid_owner_delete(&del_false));

        let mut del_extra = del;
        del_extra.insert("extra".into(), json!(1));
        assert!(!valid_owner_delete(&del_extra));

        let ctrl_payload = json!({
            "task_id": "t1",
            "user_id": 7,
            OWNER_CONTROL: {"enabled": false, "updated_at": "2026-12-01T00:00:00Z"},
        })
        .as_object()
        .unwrap()
        .clone();
        let parsed = OwnerControl::parse(&ctrl_payload).expect("valid owner control");
        assert!(!parsed.enabled);
        assert_eq!(parsed.updated_at, "2026-12-01T00:00:00Z");

        // Blank updated_at or extra payload key refused.
        let blank_ts = json!({
            "task_id": "t1",
            "user_id": 7,
            OWNER_CONTROL: {"enabled": true, "updated_at": "   "},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(OwnerControl::parse(&blank_ts).is_none());
    }

    #[test]
    fn has_project_grant_and_updates_manage_owner_paused_flag_by_task_type() {
        // Worker grant requires non-empty assignmentId; coordinator grant does not.
        let prompt_worker = json!({
            "task_type": "prompt",
            "tools_config": json!({CREATOR_GRANT_KEY: grant_json("worker", Some("a-1"))}).to_string(),
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(has_project_grant(&prompt_worker));

        let prompt_worker_no_aid = json!({
            "task_type": "prompt",
            "tools_config": {CREATOR_GRANT_KEY: grant_json("worker", None)},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(!has_project_grant(&prompt_worker_no_aid));

        // Pausing a granted prompt task sets tools_config.ownerPaused = true; resuming removes it.
        let pause = OwnerControl {
            enabled: false,
            updated_at: "2026-12-01T01:00:00Z".into(),
        };
        let paused_updates = pause.updates(&prompt_worker);
        assert_eq!(paused_updates["enabled"], 0);
        assert_eq!(paused_updates["tools_config"][OWNER_PAUSE_KEY], true);

        let mut paused_row = prompt_worker;
        paused_row.insert(
            "tools_config".into(),
            paused_updates["tools_config"].clone(),
        );
        let resume = OwnerControl {
            enabled: true,
            updated_at: "2026-12-01T02:00:00Z".into(),
        };
        let resumed_updates = resume.updates(&paused_row);
        assert_eq!(resumed_updates["enabled"], 1);
        assert!(resumed_updates["tools_config"]
            .get(OWNER_PAUSE_KEY)
            .is_none());

        // project_wake reads grant from command JSON and updates() does NOT mutate tools_config.
        let wake_row = json!({
            "task_type": PROJECT_WAKE_TYPE,
            "command": grant_json("coordinator", None).to_string(),
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(has_project_grant(&wake_row));
        let wake_updates = pause.updates(&wake_row);
        assert!(wake_updates.get("tools_config").is_none());

        // Non-granted / unsupported task type returns false and omits tools_config.
        let plain = json!({"task_type": "timer"}).as_object().unwrap().clone();
        assert!(!has_project_grant(&plain));
        assert!(pause.updates(&plain).get("tools_config").is_none());
    }
}
