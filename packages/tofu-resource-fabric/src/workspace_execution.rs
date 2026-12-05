//! Foreground commands on an authorized logical workspace binding. Result
//! text is a transport reply; the provider checkpoints only effect metadata.

use crate::command_services::CommandServices;
use crate::workspace::WorkspaceSelector;
use crate::workspace_mutation::{MutationReceipt, RemoteMutation};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io;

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
    },
    Unknown {
        detail: String,
    },
}
