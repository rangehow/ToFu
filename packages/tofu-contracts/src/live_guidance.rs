//! Scope and command fence for a browser answer to a running Turn.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const SQLITE_COORDINATOR_CAPABILITY: &str = "ownerScopedCoordinatorLiveGuidance";
pub const SQLITE_COORDINATOR_SCOPE: &str = "_nativeCoordinatorLiveGuidance";
pub const SQLITE_MANAGED_CAPABILITY: &str = "ownerScopedManagedLiveGuidance";
pub const SQLITE_MANAGED_SCOPE: &str = "_nativeManagedLiveGuidance";

/// Identify the accepted owner-only managed Attempt without consulting a caller config.
pub fn managed_source(config: &Map<String, Value>, owner: u64, conversation: &str) -> bool {
    let Some(identity) = config.get("_conversationExecutionIdentity") else {
        return false;
    };
    let Some(workspace) = config.get("_conversationWorkspace") else {
        return false;
    };
    let Some(path) = workspace["path"].as_str().filter(|path| !path.is_empty()) else {
        return false;
    };
    identity["version"] == 1
        && identity["attended"] == true
        && identity["principal"]["kind"] == "user"
        && identity["principal"]["owner_user_id"] == owner
        && identity["principal"].get("tenant_id") == Some(&Value::Null)
        && *workspace
            == json!({
                "version":1,"kind":"managed","ownerUserId":owner,"conversationId":conversation,"path":path,
            })
        && config.get("chatMode") == Some(&json!("chat"))
        && config.get("projectPath") == Some(&json!(path))
        && config.get("projectPaths") == Some(&json!([path]))
        && config.get("readOnlyPaths") == Some(&json!([]))
        && [
            crate::coordinator_report::ATTEMPT_SCOPE,
            "_projectDispatchAdmission",
            "tools",
            "_explicitToolSchemas",
            "providerRoute",
            "externalRuntime",
            "workspace",
            "workingDir",
            "working_dir",
        ]
        .iter()
        .all(|key| !config.contains_key(*key))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LiveGuidanceTarget {
    #[serde(deserialize_with = "Option::deserialize")]
    pub tenant_id: Option<u64>,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LiveGuidanceCommand {
    pub target: LiveGuidanceTarget,
    pub command_id: String,
    pub expected_projection_revision: u64,
}

impl LiveGuidanceCommand {
    pub fn is_valid(&self) -> bool {
        self.target.tenant_id.is_none_or(|tenant| tenant > 0)
            && self.expected_projection_revision <= i64::MAX as u64
            && [
                (self.target.conversation_id.as_str(), 256),
                (self.target.turn_id.as_str(), 128),
                (self.target.attempt_id.as_str(), 128),
                (self.command_id.as_str(), 256),
            ]
            .iter()
            .all(|(value, limit)| {
                !value.is_empty() && value.trim() == *value && value.chars().count() <= *limit
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{managed_source, LiveGuidanceCommand};
    use serde_json::json;

    #[test]
    fn sqlite_owner_only_target_requires_an_explicit_null_tenant() {
        let mut command = json!({
            "target":{"tenantId":null,"conversationId":"conversation","turnId":"turn","attemptId":"attempt"},
            "commandId":"answer","expectedProjectionRevision":1,
        });
        let parse = |value| serde_json::from_value::<LiveGuidanceCommand>(value);
        let sqlite = parse(command.clone()).unwrap();
        assert!(sqlite.is_valid());
        assert_eq!(serde_json::to_value(sqlite).unwrap(), command);
        command["target"]["tenantId"] = json!(2);
        assert!(parse(command.clone()).unwrap().is_valid());
        command["target"]["tenantId"] = json!(0);
        assert!(!parse(command.clone()).unwrap().is_valid());
        command["target"]
            .as_object_mut()
            .unwrap()
            .remove("tenantId");
        let missing_err = parse(command).unwrap_err().to_string();
        assert!(
            missing_err.contains("missing field `tenantId`"),
            "unexpected error: {missing_err}"
        );
    }

    #[test]
    fn managed_source_has_the_same_owner_conversation_and_workspace_roots() {
        let mut config = json!({
            "_conversationWorkspace":{"version":1,"kind":"managed","ownerUserId":1,
                "conversationId":"conversation","path":"/managed"},
            "_conversationExecutionIdentity":{"version":1,"attended":true,
                "principal":{"kind":"user","owner_user_id":1,"tenant_id":null}},
            "chatMode":"chat","projectPath":"/managed","projectPaths":["/managed"],"readOnlyPaths":[],
        });
        let matches = |config: &serde_json::Value| {
            managed_source(config.as_object().unwrap(), 1, "conversation")
        };
        assert!(matches(&config));
        assert!(!managed_source(
            config.as_object().unwrap(),
            2,
            "conversation"
        ));
        assert!(!managed_source(config.as_object().unwrap(), 1, "other"));
        config["projectPaths"] = json!(["/managed", "/unowned"]);
        assert!(!matches(&config));
        config["projectPaths"] = json!(["/managed"]);
        config["_conversationExecutionIdentity"]["principal"]["tenant_id"] = json!(1);
        assert!(!matches(&config));
        config["_conversationExecutionIdentity"]["principal"]["tenant_id"] =
            serde_json::Value::Null;
        config["_coordinatorReportScope"] = json!({});
        assert!(!matches(&config));
    }
}
