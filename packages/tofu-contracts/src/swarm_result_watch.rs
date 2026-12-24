//! Exact read-only notification for a committed native Swarm result archive.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const OPERATION: &str = "swarm_control.watch";
pub const FORMAT: &str = "tofu.swarm-control/v1";

#[derive(Clone, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub user_id: u64,
    pub conversation_id: String,
    pub run_id: String,
}

impl Scope {
    pub fn new(user_id: u64, conversation_id: &str, run_id: &str) -> Option<Self> {
        if user_id == 0
            || conversation_id.is_empty()
            || conversation_id.chars().count() > 512
            || crate::swarm_native_dispatch::native_run_digest(run_id).is_none()
        {
            return None;
        }
        Some(Self {
            user_id,
            conversation_id: conversation_id.into(),
            run_id: run_id.into(),
        })
    }

    pub fn validated(&self) -> bool {
        Self::new(self.user_id, &self.conversation_id, &self.run_id).is_some()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub cursor: Value,
    pub scope: Scope,
}
