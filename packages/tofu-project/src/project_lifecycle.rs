#![forbid(unsafe_code)]
//! Admission policy for project follow-up, stored in the project dispatch head.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectFollowUp {
    #[default]
    Active,
    Paused,
    Archived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowUpAction {
    Pause,
    Archive,
    Resume,
}

impl FollowUpAction {
    pub fn target(self) -> ProjectFollowUp {
        match self {
            Self::Pause => ProjectFollowUp::Paused,
            Self::Archive => ProjectFollowUp::Archived,
            Self::Resume => ProjectFollowUp::Active,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectLifecycle {
    pub state: ProjectFollowUp,
    pub revision: u64,
    pub reason: String,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_turn_id: Option<String>,
}

impl ProjectLifecycle {
    pub fn admits_new_work(&self) -> bool {
        self.state == ProjectFollowUp::Active
    }

    pub fn display_state(&self, has_open_obligations: bool) -> &'static str {
        match self.state {
            ProjectFollowUp::Active => "active",
            ProjectFollowUp::Paused => "paused",
            ProjectFollowUp::Archived if has_open_obligations => "archiving",
            ProjectFollowUp::Archived => "archived",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archival_closes_admission_while_delivery_drains() {
        let mut lifecycle = ProjectLifecycle::default();
        assert!(lifecycle.admits_new_work());
        lifecycle.state = FollowUpAction::Archive.target();
        assert!(!lifecycle.admits_new_work());
        assert_eq!(lifecycle.display_state(true), "archiving");
        assert_eq!(lifecycle.display_state(false), "archived");
        lifecycle.state = FollowUpAction::Resume.target();
        assert!(lifecycle.admits_new_work());
    }
}
