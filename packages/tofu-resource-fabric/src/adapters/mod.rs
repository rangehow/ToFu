//! Execution adapters.
//!
//! The Agent-facing project tools keep one semantic. This module maps that
//! semantic to Local, Native, SSH and Service transports; it never adds a
//! parallel tool family (`ssh_read_file`, `desktop_read_file`, …). A transport
//! reports what it knows in `TransportError`, which `receipt` turns into a
//! retry decision.

pub mod local;
pub mod native;
pub mod service;
pub mod ssh;

use crate::access::AccessKind;
use crate::capability::Capability;
use crate::error::{codes, FabricError, Result};
use crate::policy::OperationKind;
use crate::receipt::ExecutionOutcome;
use crate::versioning::FileVersion;
use serde::{Deserialize, Serialize};

/// A project-level operation, independent of the transport that carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceOperation {
    ListDir,
    ReadFiles,
    Search,
    Find,
    WriteFile,
    ApplyDiff,
    EditFile,
    RunCommand,
}

impl WorkspaceOperation {
    pub fn required_capability(self) -> Capability {
        let name = match self {
            Self::ListDir | Self::ReadFiles | Self::Search | Self::Find => {
                crate::capability::WORKSPACE_READ
            }
            Self::WriteFile | Self::ApplyDiff | Self::EditFile => {
                crate::capability::WORKSPACE_WRITE
            }
            Self::RunCommand => crate::capability::WORKSPACE_EXEC,
        };
        crate::capability::capability(name)
    }

    pub fn operation_kind(self) -> OperationKind {
        match self {
            Self::ListDir | Self::ReadFiles | Self::Search | Self::Find => OperationKind::Read,
            Self::WriteFile | Self::ApplyDiff | Self::EditFile => OperationKind::Write,
            Self::RunCommand => OperationKind::Execute,
        }
    }
}

/// Transport-level failure classes. The distinctions are the whole point:
/// only the first two may be retried without observing remote state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum TransportError {
    /// Nothing was sent, or the transport proved the request did not execute.
    NotSent { detail: String, retryable: bool },
    /// The remote side executed and then reported a failure.
    ExecutedThenFailed { detail: String },
    /// The request may have executed; no reply was received.
    Unknown { detail: String },
    /// Refused before execution by permission/capability/path policy.
    Refused { detail: String },
    /// The write carried a stale version token. The digest is the remote
    /// state's digest when the adapter could read it.
    VersionConflict { current_digest: Option<String> },
}

impl TransportError {
    pub fn outcome(&self, _operation: OperationKind) -> ExecutionOutcome {
        match self {
            Self::NotSent { detail, retryable } => ExecutionOutcome::Failed {
                executed: false,
                retryable: *retryable,
                detail: Some(detail.clone()),
            },
            Self::ExecutedThenFailed { detail } => ExecutionOutcome::Failed {
                executed: true,
                retryable: false,
                detail: Some(detail.clone()),
            },
            Self::Unknown { detail } => ExecutionOutcome::Unknown {
                detail: Some(detail.clone()),
            },
            Self::Refused { detail } => ExecutionOutcome::Refused {
                detail: Some(detail.clone()),
            },
            Self::VersionConflict { current_digest } => ExecutionOutcome::Failed {
                executed: false,
                // A conflict is resolved by re-reading, never by replaying
                // the same write.
                retryable: false,
                detail: Some(match current_digest {
                    Some(digest) => {
                        format!("version conflict: remote digest {digest}")
                    }
                    None => "version conflict: remote state differs".into(),
                }),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteResult {
    pub version: FileVersion,
    pub created: bool,
}

/// The uniform transport surface. Implementations validate that every path is
/// inside the transport's declared root before touching a filesystem.
pub trait WorkspaceTransport {
    fn access_kind(&self) -> AccessKind;

    fn read(&self, absolute_path: &str) -> std::result::Result<Vec<u8>, TransportError>;

    fn stat(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<Option<FileVersion>, TransportError>;

    /// Write `bytes` only when the remote state matches `expected` (`None`
    /// means "the file must not exist").
    fn write(
        &self,
        absolute_path: &str,
        expected: Option<&FileVersion>,
        bytes: &[u8],
    ) -> std::result::Result<WriteResult, TransportError>;
}

/// Map one operation to the capability the transport must be able to carry.
pub fn transport_supports(kind: AccessKind, operation: WorkspaceOperation) -> Result<()> {
    let capability = operation.required_capability();
    let support = crate::access::support(kind, &capability);
    if !support.is_possible() {
        return Err(FabricError::new(
            codes::CAPABILITY_MISSING,
            format!("{} cannot carry {operation:?}", kind.as_str()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operations_map_to_the_existing_capability_vocabulary() {
        assert_eq!(
            WorkspaceOperation::ReadFiles.required_capability().as_str(),
            crate::capability::WORKSPACE_READ
        );
        assert_eq!(
            WorkspaceOperation::EditFile.required_capability().as_str(),
            crate::capability::WORKSPACE_WRITE
        );
        assert_eq!(
            WorkspaceOperation::RunCommand.operation_kind(),
            OperationKind::Execute
        );
    }

    #[test]
    fn version_conflict_is_not_retryable_blindly() {
        let error = TransportError::VersionConflict {
            current_digest: None,
        };
        let outcome = error.outcome(OperationKind::Write);
        assert_eq!(
            outcome,
            ExecutionOutcome::Failed {
                executed: false,
                retryable: false,
                detail: Some("version conflict: remote state differs".into())
            }
        );
        assert_eq!(
            crate::receipt::decide(OperationKind::Write, &outcome).action,
            crate::receipt::RetryAction::Stop
        );
    }
}
