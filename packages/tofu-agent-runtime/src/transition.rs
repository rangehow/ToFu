//! Pure session-transition state machine for switching models, workspaces, or
//! external agent CLIs within one ToFu conversation.
//!
//! Zero I/O: callers pass the current binding (if any), target binding,
//! target capabilities, and any previously stored binding for the target
//! runtime instance. The planner decides whether to reuse the live session,
//! switch models in place, restart and resume, or open a new native session
//! with either a full or incremental delta handoff.

use crate::contracts::RuntimeCapabilities;
use crate::session::RuntimeSessionBinding;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStrategy {
    #[default]
    FullSummary,
    DeltaSinceLastSeen,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionRejectReason {
    TargetUnavailable,
    CrossOwnerForbidden,
    InvalidTarget,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionTransition {
    Reuse,
    SwitchModelInSession,
    RestartAndResume {
        external_session_id: String,
    },
    CreateWithHandoff {
        strategy: HandoffStrategy,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        resume_external_session_id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        since_turn_id: String,
    },
    Reject {
        reason: TransitionRejectReason,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionTransitionState {
    pub owner_id: String,
    pub driver: String,
    pub runtime_instance_id: String,
    pub environment_id: String,
    pub workspace_id: String,
    pub model: String,
    pub approval_policy: String,
    pub external_session_id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionTransitionTarget {
    pub owner_id: String,
    pub driver: String,
    pub runtime_instance_id: String,
    pub environment_id: String,
    pub workspace_id: String,
    pub model: String,
    pub approval_policy: String,
    pub available: bool,
    pub capabilities: RuntimeCapabilities,
    /// True when the driver can change models on the next turn without restarting its process.
    pub supports_in_session_model_switch: bool,
}

/// Decide the minimal valid transition from `current` to `target`.
///
/// `prior_target_binding` is the conversation's previously committed binding
/// for `target.runtime_instance_id`, if any (e.g. when bouncing Codex -> Claude
/// -> back to Codex). When present and `target.capabilities.supports_native_resume`
/// holds, the planner selects `DeltaSinceLastSeen` so the resumed native session
/// retains its own history and receives only intervening turns.
pub fn decide_session_transition(
    current: Option<&SessionTransitionState>,
    target: &SessionTransitionTarget,
    prior_target_binding: Option<&RuntimeSessionBinding>,
) -> SessionTransition {
    if target.owner_id.trim().is_empty()
        || target.driver.trim().is_empty()
        || target.runtime_instance_id.trim().is_empty()
    {
        return SessionTransition::Reject {
            reason: TransitionRejectReason::InvalidTarget,
        };
    }
    if !target.available {
        return SessionTransition::Reject {
            reason: TransitionRejectReason::TargetUnavailable,
        };
    }
    if let Some(cur) = current {
        if cur.owner_id != target.owner_id {
            return SessionTransition::Reject {
                reason: TransitionRejectReason::CrossOwnerForbidden,
            };
        }
    }
    if let Some(prior) = prior_target_binding {
        if prior.owner_id != target.owner_id {
            return SessionTransition::Reject {
                reason: TransitionRejectReason::CrossOwnerForbidden,
            };
        }
    }

    let delta_or_full = || -> SessionTransition {
        if let Some(prior) = prior_target_binding {
            if prior.runtime_instance_id == target.runtime_instance_id
                && prior.environment_id == target.environment_id
                && (prior.workspace_id.is_empty() || prior.workspace_id == target.workspace_id)
                && !prior.external_session_id.is_empty()
                && !prior.last_committed_turn_id.is_empty()
                && target.capabilities.supports_native_resume
            {
                return SessionTransition::CreateWithHandoff {
                    strategy: HandoffStrategy::DeltaSinceLastSeen,
                    resume_external_session_id: prior.external_session_id.clone(),
                    since_turn_id: prior.last_committed_turn_id.clone(),
                };
            }
        }
        SessionTransition::CreateWithHandoff {
            strategy: HandoffStrategy::FullSummary,
            resume_external_session_id: String::new(),
            since_turn_id: String::new(),
        }
    };

    let Some(cur) = current else {
        return delta_or_full();
    };

    let same_instance = cur.driver == target.driver
        && cur.runtime_instance_id == target.runtime_instance_id
        && cur.environment_id == target.environment_id;

    if !same_instance {
        return delta_or_full();
    }

    let workspace_changed = cur.workspace_id != target.workspace_id;
    let approval_changed = cur.approval_policy != target.approval_policy;
    let model_changed = cur.model != target.model;

    if workspace_changed {
        return SessionTransition::CreateWithHandoff {
            strategy: HandoffStrategy::FullSummary,
            resume_external_session_id: String::new(),
            since_turn_id: String::new(),
        };
    }

    if approval_changed {
        if target.capabilities.supports_native_resume && !cur.external_session_id.is_empty() {
            return SessionTransition::RestartAndResume {
                external_session_id: cur.external_session_id.clone(),
            };
        }
        return SessionTransition::CreateWithHandoff {
            strategy: HandoffStrategy::FullSummary,
            resume_external_session_id: String::new(),
            since_turn_id: String::new(),
        };
    }

    if model_changed {
        if target.supports_in_session_model_switch {
            return SessionTransition::SwitchModelInSession;
        }
        if target.capabilities.supports_native_resume && !cur.external_session_id.is_empty() {
            return SessionTransition::RestartAndResume {
                external_session_id: cur.external_session_id.clone(),
            };
        }
        return SessionTransition::CreateWithHandoff {
            strategy: HandoffStrategy::FullSummary,
            resume_external_session_id: String::new(),
            since_turn_id: String::new(),
        };
    }

    SessionTransition::Reuse
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{ContextAuthority, RuntimeCapabilities};

    fn caps(native_resume: bool) -> RuntimeCapabilities {
        RuntimeCapabilities {
            context_authority: ContextAuthority::External,
            supports_model_round: false,
            supports_system_prompt: true,
            supports_context_injection: true,
            supports_native_resume: native_resume,
            supports_native_fork: false,
            supports_native_compaction: false,
            supports_steering: false,
            supports_mcp: false,
            supports_approvals: true,
            supports_usage: true,
            supports_background_execution: false,
            protocol_version: "test".to_string(),
            evidence: Vec::new(),
        }
    }

    fn base_state() -> SessionTransitionState {
        SessionTransitionState {
            owner_id: "user-1".to_string(),
            driver: "codex_app_server".to_string(),
            runtime_instance_id: "codex-acct-a".to_string(),
            environment_id: "local".to_string(),
            workspace_id: "/repo".to_string(),
            model: "gpt-5.3-codex".to_string(),
            approval_policy: "on-request".to_string(),
            external_session_id: "thr_1".to_string(),
        }
    }

    fn base_target() -> SessionTransitionTarget {
        SessionTransitionTarget {
            owner_id: "user-1".to_string(),
            driver: "codex_app_server".to_string(),
            runtime_instance_id: "codex-acct-a".to_string(),
            environment_id: "local".to_string(),
            workspace_id: "/repo".to_string(),
            model: "gpt-5.3-codex".to_string(),
            approval_policy: "on-request".to_string(),
            available: true,
            capabilities: caps(true),
            supports_in_session_model_switch: true,
        }
    }

    #[test]
    fn reuses_identical_session_and_switches_model_in_place() {
        let cur = base_state();
        let mut target = base_target();
        assert_eq!(
            decide_session_transition(Some(&cur), &target, None),
            SessionTransition::Reuse
        );

        target.model = "gpt-5.4".to_string();
        assert_eq!(
            decide_session_transition(Some(&cur), &target, None),
            SessionTransition::SwitchModelInSession
        );

        target.supports_in_session_model_switch = false;
        assert_eq!(
            decide_session_transition(Some(&cur), &target, None),
            SessionTransition::RestartAndResume {
                external_session_id: "thr_1".to_string()
            }
        );
    }

    #[test]
    fn isolates_accounts_and_uses_delta_handoff_when_returning_to_prior_cli() {
        let cur_claude = SessionTransitionState {
            driver: "claude_code".to_string(),
            runtime_instance_id: "claude-acct-a".to_string(),
            external_session_id: "cl_9".to_string(),
            ..base_state()
        };
        let target_codex = base_target();
        let prior_codex = RuntimeSessionBinding {
            conversation_id: "conv-1".to_string(),
            owner_id: "user-1".to_string(),
            runtime_instance_id: "codex-acct-a".to_string(),
            external_session_id: "thr_1".to_string(),
            environment_id: "local".to_string(),
            workspace_id: "/repo".to_string(),
            generation: 1,
            last_committed_turn_id: "turn-4".to_string(),
            delivered_context_digest: "abc".to_string(),
            handoff_record_id: "h-1".to_string(),
            updated_at: 10.0,
        };

        assert_eq!(
            decide_session_transition(Some(&cur_claude), &target_codex, Some(&prior_codex)),
            SessionTransition::CreateWithHandoff {
                strategy: HandoffStrategy::DeltaSinceLastSeen,
                resume_external_session_id: "thr_1".to_string(),
                since_turn_id: "turn-4".to_string(),
            }
        );

        // Two different accounts on the same driver never share mutable state.
        let mut acct_b = base_target();
        acct_b.runtime_instance_id = "codex-acct-b".to_string();
        assert_eq!(
            decide_session_transition(Some(&base_state()), &acct_b, Some(&prior_codex)),
            SessionTransition::CreateWithHandoff {
                strategy: HandoffStrategy::FullSummary,
                resume_external_session_id: String::new(),
                since_turn_id: String::new(),
            }
        );
    }

    #[test]
    fn enforces_owner_boundary_and_availability() {
        let cur = base_state();
        let mut target = base_target();
        target.owner_id = "user-2".to_string();
        assert_eq!(
            decide_session_transition(Some(&cur), &target, None),
            SessionTransition::Reject {
                reason: TransitionRejectReason::CrossOwnerForbidden
            }
        );

        target.owner_id = "user-1".to_string();
        target.available = false;
        assert_eq!(
            decide_session_transition(Some(&cur), &target, None),
            SessionTransition::Reject {
                reason: TransitionRejectReason::TargetUnavailable
            }
        );
    }
}
