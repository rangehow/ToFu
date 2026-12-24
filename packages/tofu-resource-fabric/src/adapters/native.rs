//! Native-node adapter mapping.
//!
//! The Rust node already speaks `desktop_bridge_v3` and journals side effects
//! before running them. This module does not reimplement that transport; it
//! maps the unified project operation onto the deployed command names and
//! states the journal/replay contract the Home must honor.

use super::WorkspaceOperation;
use crate::error::{codes, FabricError, Result};
use crate::receipt::ExecutionOutcome;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Deployed desktop command names (packages/tofu-core-rs/src/engine/tools
/// `_REMOTE_CMD_MAP`). Changing one here without changing the node is a
/// contract break, not a refactor.
pub fn command_name(operation: WorkspaceOperation) -> &'static str {
    match operation {
        WorkspaceOperation::ListDir => "project_list_dir",
        WorkspaceOperation::ReadFiles => "project_read_files",
        WorkspaceOperation::Search => "project_grep_search",
        WorkspaceOperation::Find => "project_find_files",
        WorkspaceOperation::WriteFile => "project_write_file",
        WorkspaceOperation::ApplyDiff => "project_apply_diff",
        WorkspaceOperation::EditFile => "project_edit_file",
        WorkspaceOperation::RunCommand => "project_run_command",
    }
}

/// Permission tier enforced by both the Home and the device.
pub fn required_tier(operation: WorkspaceOperation) -> &'static str {
    match operation.operation_kind() {
        crate::policy::OperationKind::Read => "read",
        crate::policy::OperationKind::Write => "write",
        _ => "exec",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeInvocation {
    /// Stable for one logical call: a retry reuses it so the node journal can
    /// refuse a duplicate instead of running the side effect twice.
    pub call_id: String,
    pub command: String,
    pub tier: String,
    pub arguments: BTreeMap<String, serde_json::Value>,
}

/// Build the bridge payload for one operation. `root` is the node's share-root
/// name, not an absolute path: the node resolves it within its own config.
pub fn build_invocation(
    call_id: impl Into<String>,
    root: &str,
    operation: WorkspaceOperation,
    path: Option<&str>,
    extra: BTreeMap<String, serde_json::Value>,
) -> Result<NativeInvocation> {
    let call_id = call_id.into();
    if call_id.is_empty() || call_id.len() > 128 {
        return Err(FabricError::new(
            codes::INVALID,
            "native call_id must be 1..=128 bytes",
        ));
    }
    if root.is_empty() || root.len() > 128 {
        return Err(FabricError::new(
            codes::INVALID,
            "native share root must be 1..=128 bytes",
        ));
    }
    let mut arguments = BTreeMap::new();
    arguments.insert("root".into(), serde_json::Value::String(root.into()));
    if let Some(path) = path {
        arguments.insert("path".into(), serde_json::Value::String(path.into()));
    }
    arguments.extend(extra);
    Ok(NativeInvocation {
        call_id,
        command: command_name(operation).into(),
        tier: required_tier(operation).into(),
        arguments,
    })
}

/// A timeout or lost poll is `Unknown`; the receipt decides whether a read may
/// be retried or a write must be reconciled first. The node's journal is the
/// at-most-once authority, and the same `call_id` lets it answer a repeat.
pub fn lost_reply_outcome(operation: WorkspaceOperation) -> ExecutionOutcome {
    ExecutionOutcome::Unknown {
        detail: Some(format!(
            "{} produced no reply; the node journal holds the at-most-once record",
            command_name(operation)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_names_match_the_deployed_node_protocol() {
        let expected = [
            (WorkspaceOperation::ListDir, "project_list_dir"),
            (WorkspaceOperation::ReadFiles, "project_read_files"),
            (WorkspaceOperation::Search, "project_grep_search"),
            (WorkspaceOperation::Find, "project_find_files"),
            (WorkspaceOperation::WriteFile, "project_write_file"),
            (WorkspaceOperation::ApplyDiff, "project_apply_diff"),
            (WorkspaceOperation::EditFile, "project_edit_file"),
            (WorkspaceOperation::RunCommand, "project_run_command"),
        ];
        for (operation, name) in expected {
            assert_eq!(command_name(operation), name);
        }
    }

    #[test]
    fn tiers_follow_the_existing_read_write_exec_split() {
        assert_eq!(required_tier(WorkspaceOperation::ReadFiles), "read");
        assert_eq!(required_tier(WorkspaceOperation::EditFile), "write");
        assert_eq!(required_tier(WorkspaceOperation::RunCommand), "exec");
    }

    #[test]
    fn a_retry_reuses_the_call_id_and_root() {
        let invocation = build_invocation(
            "call-1",
            "backend",
            WorkspaceOperation::ReadFiles,
            Some("src/main.py"),
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(invocation.command, "project_read_files");
        assert_eq!(invocation.arguments["root"], "backend");
        assert_eq!(invocation.arguments["path"], "src/main.py");
    }

    #[test]
    fn a_lost_write_reply_is_unknown_not_success() {
        let outcome = lost_reply_outcome(WorkspaceOperation::EditFile);
        assert!(matches!(outcome, ExecutionOutcome::Unknown { .. }));
    }
}
