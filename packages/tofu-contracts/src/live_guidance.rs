//! Scope and command fence for a browser answer to a running Turn.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LiveGuidanceTarget {
    pub tenant_id: u64,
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
        self.target.tenant_id > 0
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
