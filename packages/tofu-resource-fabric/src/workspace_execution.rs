//! Foreground commands on an authorized logical workspace binding. Result
//! text is a transport reply; the provider checkpoints only effect metadata.

use crate::command_services::CommandServices;
use crate::workspace::{logical_workspace_uri, ResolvedPath, WorkspaceSelector};
use crate::workspace_mutation::{MutationReceipt, RemoteMutation};
use crate::{
    capability::{capability, WORKSPACE_EXEC},
    changes::ChangeIntent,
    Inventory,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::{fmt, io};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExecRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<WorkspaceSelector>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub runtimes: BTreeSet<String>,
    pub command: String,
    pub timeout_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub home_only: bool,
    #[serde(default, skip_serializing_if = "CommandServices::is_empty")]
    pub services: CommandServices,
}

impl WorkspaceExecRequest {
    pub fn validate(&self) -> io::Result<()> {
        match (&self.selection, self.uri.is_empty()) {
            (None, false) => {}
            (Some(selection), true) if !selection.workspace.trim().is_empty() => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose a registered workspace or a workspace directory address.",
                ))
            }
        }
        if self.runtimes.iter().any(|name| name.trim().is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Use nonempty toolchain names.",
            ));
        }
        validate_command(&self.command, self.timeout_seconds)?;
        self.services.validate_request()
    }
}

pub fn validate_command(command: &str, timeout_seconds: Option<f64>) -> io::Result<()> {
    if command.trim().is_empty()
        || command.contains('\0')
        || timeout_seconds.is_some_and(|seconds| {
            std::time::Duration::try_from_secs_f64(seconds)
                .ok()
                .and_then(|elapsed| std::time::Instant::now().checked_add(elapsed))
                .is_none()
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Provide a nonempty command and a valid command timeout.",
        ));
    }
    Ok(())
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExecCommand {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_receipts: bool,
    pub root_id: crate::ResourceId,
    pub root_path: String,
    pub operation: RemoteMutation,
    pub command: String,
    pub timeout_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "CommandServices::is_empty")]
    pub services: CommandServices,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkspaceExecResult {
    pub receipt: MutationReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<CommandOutput>,
}

/// A writable workspace whose execution grant is missing. The Home validates
/// the live command transport before returning this recovery action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExecutionApproval {
    workspace: String,
}

impl WorkspaceExecutionApproval {
    pub const CODE: &str = "workspace_execution_approval_required";

    pub fn missing_grant(inventory: &Inventory, writable: &ResolvedPath, now: f64) -> Option<Self> {
        if writable.read_only {
            return None;
        }
        let (_, resource) = inventory.resource(&writable.resource_id)?;
        let execute = capability(WORKSPACE_EXEC);
        let granted = inventory
            .granted_capabilities_for_path(resource, &writable.relative, now)
            .ok()?;
        if granted.contains(&execute)
            || !resource.declared.contains(&execute)
            || !resource.available.contains(&execute)
        {
            return None;
        }
        Some(Self {
            workspace: logical_workspace_uri(&writable.workspace_id, &writable.alias, ""),
        })
    }

    pub fn refusal(&self) -> Value {
        json!({
            "code": Self::CODE,
            "message": self.to_string(),
            "review_request": ChangeIntent::EnableWorkspaceExecution { workspace: self.workspace.clone(), alias: None },
            "next_action": "Use resource_change with review_request to prepare the owner review. Wait for approval before retrying the command."
        })
    }
}

impl fmt::Display for WorkspaceExecutionApproval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Commands in this workspace require workspace.exec approval.")
    }
}

impl std::error::Error for WorkspaceExecutionApproval {}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkspaceExecReply {
    Finished {
        node: crate::NodeId,
        output: CommandOutput,
    },
    Stopped {
        entered: bool,
    },
    Refused {
        detail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval: Option<WorkspaceExecutionApproval>,
    },
    Unknown {
        detail: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{capability::WORKSPACE_WRITE, registered, workspace::resolve_workspace_uri_for};

    #[test]
    fn approval_targets_the_binding_root_and_requires_an_available_missing_grant() {
        let config = json!({
            "home_roots":[{"resource_id":"documents","name":"Documents","path":"/srv/docs"}],
            "workspaces":[{"id":"report","name":"Report","bindings":[
                {"alias":"files","node_id":"home","resource_id":"documents","mode":"read_write"}
            ]}],
            "grants":[{"id":"write-drafts","node_id":"home","resource_id":"documents",
                "capabilities":["workspace.write"],"path_prefix":"drafts"}]
        });
        let mut inventory =
            registered::project(config.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
        let writable = resolve_workspace_uri_for(
            &inventory,
            "tofu://workspace/report/files/drafts/spring",
            WORKSPACE_WRITE,
            1.0,
        )
        .unwrap();
        let approval =
            WorkspaceExecutionApproval::missing_grant(&inventory, &writable, 1.0).unwrap();
        assert_eq!(
            approval.refusal()["review_request"],
            json!({
                "operation":"enable_workspace_execution","workspace":"tofu://workspace/report/files/"
            })
        );
        let mut read_only = writable.clone();
        read_only.read_only = true;
        assert!(WorkspaceExecutionApproval::missing_grant(&inventory, &read_only, 1.0).is_none());
        inventory.grants[0]
            .capabilities
            .insert(capability(WORKSPACE_EXEC));
        assert!(WorkspaceExecutionApproval::missing_grant(&inventory, &writable, 1.0).is_none());
        inventory.grants[0]
            .capabilities
            .remove(&capability(WORKSPACE_EXEC));
        inventory.nodes[0].resources[0]
            .available
            .remove(&capability(WORKSPACE_EXEC));
        assert!(WorkspaceExecutionApproval::missing_grant(&inventory, &writable, 1.0).is_none());
    }

    #[test]
    fn legacy_refusals_decode_without_an_approval() {
        let reply: WorkspaceExecReply =
            serde_json::from_str(r#"{"state":"refused","detail":"Denied"}"#).unwrap();
        assert!(matches!(
            reply,
            WorkspaceExecReply::Refused { approval: None, .. }
        ));
    }
}
