//! Control frames for the native workspace data plane. Only the content
//! version travels in the command result. File bytes use the paired link.
use crate::{
    migration::TreeVersion,
    workspace_directory::DirectoryRead,
    workspace_file::FileRead,
    workspace_mutation::{RemoteMutation, RemoteUpload},
    ResourceId,
};
use serde::{Deserialize, Serialize};

pub const FEATURE: &str = "workspace_transfer";
pub const VERSION: &str = "resource_workspace_version";
pub const EXPORT: &str = "resource_workspace_export";
pub const IMPORT: &str = "resource_workspace_import";
pub const READ_FEATURE: &str = "workspace_read";
pub const READ: &str = "resource_workspace_read";
pub const LIST_FEATURE: &str = "workspace_list";
pub const LIST: &str = "resource_workspace_list";
pub const MUTATION_FEATURE: &str = "workspace_mutation";
pub const MUTATE: &str = "resource_workspace_mutate";
pub const UPLOAD_FEATURE: &str = "workspace_file_upload";
pub const UPLOAD_FILE: &str = "resource_workspace_upload_file";
pub const SEAL_MUTATION: &str = "resource_workspace_seal_mutation";
pub const EXEC_FEATURE: &str = "workspace_exec";
pub const EXEC_SERVICES_FEATURE: &str = "workspace_exec_services";
pub const EXEC_SERVICES_WEB_VERSION: u64 = 2;
pub const EXEC_SERVICES_NAMED_HTTP_VERSION: u64 = 3;
pub const EXECUTE: &str = "resource_workspace_execute";
pub const EXEC_CANCEL_FEATURE: &str = "workspace_exec_cancel";
pub const CANCEL_EXECUTION: &str = "resource_workspace_cancel_execution";
pub const STREAM_PREFIX: &str = "/api/desktop/workspace-stream/";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorkspaceCommand {
    pub root_id: ResourceId,
    pub root_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<TreeVersion>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorkspaceRead {
    pub root_id: ResourceId,
    pub root_path: String,
    pub file: FileRead,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorkspaceList {
    pub root_id: ResourceId,
    pub root_path: String,
    pub directory: DirectoryRead,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorkspaceMutation {
    pub root_id: ResourceId,
    pub root_path: String,
    pub mutation: RemoteMutation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorkspaceUpload {
    pub root_id: ResourceId,
    pub root_path: String,
    pub upload: RemoteUpload,
}

pub fn feature_for_command(name: &str) -> Option<&'static str> {
    match name {
        VERSION | EXPORT | IMPORT => Some(FEATURE),
        READ => Some(READ_FEATURE),
        LIST => Some(LIST_FEATURE),
        MUTATE | SEAL_MUTATION => Some(MUTATION_FEATURE),
        UPLOAD_FILE => Some(UPLOAD_FEATURE),
        EXECUTE => Some(EXEC_FEATURE),
        CANCEL_EXECUTION => Some(EXEC_CANCEL_FEATURE),
        _ => None,
    }
}

pub fn is_command(name: &str) -> bool {
    feature_for_command(name).is_some()
}

pub fn valid_transfer_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}
