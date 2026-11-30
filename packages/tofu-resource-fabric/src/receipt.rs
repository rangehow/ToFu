//! Execution receipts and retry semantics.
//!
//! A network timeout is not a failed execution. The receipt records what is
//! actually known, and the retry decision distinguishes:
//!
//! - the request was never sent: retry is safe;
//! - the remote side confirmed it did not execute: retry is safe;
//! - the remote side executed and reported failure: reconcile first;
//! - the result is unknown: reconcile first for any side effect.
//!
//! This module never replays by itself; it only decides what a caller may do.

use crate::access::AccessKind;
use crate::error::{codes, FabricError, Result};
use crate::ids::{CallId, NodeId, ResourceId};
use crate::policy::OperationKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum ExecutionOutcome {
    Succeeded,
    /// A definite failure. `executed` says whether the remote side may have
    /// changed state before failing.
    Failed {
        executed: bool,
        retryable: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// The request may have reached the remote side; its effect is unknown.
    Unknown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// The Home refused before sending anything (permission, capability, path).
    Refused {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

/// The durable-shaped receipt a node or adapter returns. It names the real
/// execution location so a multi-node result is traceable to its node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReceipt {
    pub call_id: CallId,
    pub node_id: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<ResourceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessKind>,
    pub operation: OperationKind,
    pub outcome: ExecutionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ExecutionReceipt {
    pub fn validate(&self) -> Result<()> {
        for (label, value) in [
            ("started_at", self.started_at),
            ("finished_at", self.finished_at),
        ] {
            if let Some(value) = value {
                if !value.is_finite() || value < 0.0 {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!("{label} must be a finite non-negative timestamp"),
                    ));
                }
            }
        }
        if let (Some(started), Some(finished)) = (self.started_at, self.finished_at) {
            if finished < started {
                return Err(FabricError::new(
                    codes::INVALID,
                    "finished_at precedes started_at",
                ));
            }
        }
        Ok(())
    }

    pub fn retry_decision(&self) -> Result<RetryDecision> {
        self.validate()?;
        Ok(decide(self.operation, &self.outcome))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryAction {
    Done,
    Retry,
    Reconcile,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryDecision {
    pub action: RetryAction,
    pub reason: String,
    /// True when the caller must observe the remote state before any replay.
    pub requires_reconciliation: bool,
}

pub fn decide(operation: OperationKind, outcome: &ExecutionOutcome) -> RetryDecision {
    match outcome {
        ExecutionOutcome::Succeeded => RetryDecision {
            action: RetryAction::Done,
            reason: "the operation succeeded".into(),
            requires_reconciliation: false,
        },
        ExecutionOutcome::Refused { .. } => RetryDecision {
            action: RetryAction::Stop,
            reason: "the Home refused the operation; a retry would repeat the refusal".into(),
            requires_reconciliation: false,
        },
        ExecutionOutcome::Failed {
            executed: false,
            retryable: true,
            ..
        } => RetryDecision {
            action: RetryAction::Retry,
            reason: "the request was not executed; a retry is safe".into(),
            requires_reconciliation: false,
        },
        ExecutionOutcome::Failed {
            executed: false,
            retryable: false,
            ..
        } => RetryDecision {
            action: RetryAction::Stop,
            reason: "the operation failed before execution and is not retryable".into(),
            requires_reconciliation: false,
        },
        ExecutionOutcome::Failed {
            executed: true, ..
        } => RetryDecision {
            action: RetryAction::Reconcile,
            reason: "the remote side executed before failing; observe its state before replay"
                .into(),
            requires_reconciliation: true,
        },
        ExecutionOutcome::Unknown { .. } => {
            if operation.is_side_effecting() {
                RetryDecision {
                    action: RetryAction::Reconcile,
                    reason: format!(
                        "{operation:?} has an unknown result; compare the remote state before replay"
                    ),
                    requires_reconciliation: true,
                }
            } else {
                RetryDecision {
                    action: RetryAction::Retry,
                    reason: "a read result is unknown; retrying cannot double an effect".into(),
                    requires_reconciliation: false,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(operation: OperationKind, outcome: ExecutionOutcome) -> ExecutionReceipt {
        ExecutionReceipt {
            call_id: CallId::parse("call-1").unwrap(),
            node_id: NodeId::parse("backend-server").unwrap(),
            resource_id: Some(ResourceId::parse("backend").unwrap()),
            access: Some(AccessKind::Ssh),
            operation,
            outcome,
            started_at: Some(100.0),
            finished_at: Some(101.0),
            detail: None,
        }
    }

    #[test]
    fn a_read_timeout_is_retried() {
        let decision = receipt(
            OperationKind::Read,
            ExecutionOutcome::Unknown { detail: None },
        )
        .retry_decision()
        .unwrap();
        assert_eq!(decision.action, RetryAction::Retry);
        assert!(!decision.requires_reconciliation);
    }

    #[test]
    fn an_unknown_write_is_never_replayed_blindly() {
        let decision = receipt(
            OperationKind::Write,
            ExecutionOutcome::Unknown { detail: None },
        )
        .retry_decision()
        .unwrap();
        assert_eq!(decision.action, RetryAction::Reconcile);
        assert!(decision.requires_reconciliation);
    }

    #[test]
    fn a_write_that_was_never_sent_may_be_retried() {
        let decision = receipt(
            OperationKind::Write,
            ExecutionOutcome::Failed {
                executed: false,
                retryable: true,
                detail: Some("connection refused".into()),
            },
        )
        .retry_decision()
        .unwrap();
        assert_eq!(decision.action, RetryAction::Retry);
    }

    #[test]
    fn a_write_that_executed_before_failing_requires_reconciliation() {
        let decision = receipt(
            OperationKind::Write,
            ExecutionOutcome::Failed {
                executed: true,
                retryable: true,
                detail: None,
            },
        )
        .retry_decision()
        .unwrap();
        assert_eq!(decision.action, RetryAction::Reconcile);
    }

    #[test]
    fn a_refusal_is_stopped() {
        let decision = receipt(
            OperationKind::Write,
            ExecutionOutcome::Refused {
                detail: Some("read-only".into()),
            },
        )
        .retry_decision()
        .unwrap();
        assert_eq!(decision.action, RetryAction::Stop);
    }

    #[test]
    fn a_receipt_names_the_real_node_and_rejects_bad_times() {
        let mut receipt = receipt(OperationKind::Read, ExecutionOutcome::Succeeded);
        assert_eq!(receipt.node_id.as_str(), "backend-server");
        receipt.finished_at = Some(50.0);
        assert!(receipt.validate().is_err());
    }
}
