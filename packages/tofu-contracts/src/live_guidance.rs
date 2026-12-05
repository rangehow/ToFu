//! Scope and command fence for a browser answer to a running Turn.

use serde::{Deserialize, Serialize};

pub const SQLITE_COORDINATOR_CAPABILITY: &str = "ownerScopedCoordinatorLiveGuidance";
pub const SQLITE_COORDINATOR_SCOPE: &str = "_nativeCoordinatorLiveGuidance";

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
    use super::LiveGuidanceCommand;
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
        command["target"].as_object_mut().unwrap().remove("tenantId");
        assert!(parse(command).is_err());
    }
}
