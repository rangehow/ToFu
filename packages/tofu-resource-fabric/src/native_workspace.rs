//! Control frames for the native workspace data plane. Only the content
//! version travels in the command result. File bytes use the paired link.
use crate::{migration::TreeVersion, ResourceId};
use serde::{Deserialize, Serialize};

pub const FEATURE: &str = "workspace_transfer";
pub const VERSION: &str = "resource_workspace_version";
pub const EXPORT: &str = "resource_workspace_export";
pub const IMPORT: &str = "resource_workspace_import";
pub const STREAM_PREFIX: &str = "/api/desktop/workspace-stream/";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorkspaceCommand {
    pub root_id: ResourceId,
    pub root_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<TreeVersion>,
}

pub fn is_command(name: &str) -> bool {
    matches!(name, VERSION | EXPORT | IMPORT)
}

pub fn valid_transfer_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}
