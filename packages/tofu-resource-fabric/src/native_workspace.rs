//! Control frames for the native workspace data plane. Only the content
//! version travels in the command result. File bytes use the paired link.
use crate::{
    migration::TreeVersion, workspace_directory::DirectoryRead, workspace_file::FileRead,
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

pub fn feature_for_command(name: &str) -> Option<&'static str> {
    match name {
        VERSION | EXPORT | IMPORT => Some(FEATURE),
        READ => Some(READ_FEATURE),
        LIST => Some(LIST_FEATURE),
        _ => None,
    }
}

pub fn is_command(name: &str) -> bool {
    feature_for_command(name).is_some()
}

pub fn valid_transfer_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}
