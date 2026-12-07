//! Pure-Rust domain operations for `lib/desktop_dist/`.

pub mod installer_art;
pub mod mirror;
pub mod platforms;
pub mod store;

use serde_json::Value;

use crate::error::{OpsError, OpsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    // installer_art
    "desktop_dist_installer_art_render",
    // platforms
    "desktop_dist_platforms_detect_os",
    "desktop_dist_platforms_detect_arch",
    "desktop_dist_platforms_rows_for",
    "desktop_dist_platforms_assets_from_checksums",
    "desktop_dist_platforms_release_from_tag_url",
    "desktop_dist_platforms_match_assets",
    // store
    "desktop_dist_store_artifact_path",
    "desktop_dist_store_load_manifest",
    "desktop_dist_store_artifacts",
    "desktop_dist_store_resolve_file",
    "desktop_dist_store_find_for_platform",
    "desktop_dist_store_find_node_binary",
    "desktop_dist_store_stage_node_binary",
    "desktop_dist_store_version_key",
    "desktop_dist_store_older_than_server",
    "desktop_dist_store_ages",
    "desktop_dist_store_plan_prune",
    "desktop_dist_store_unlink_retired",
    "desktop_dist_store_mutate_manifest",
    // mirror
    "desktop_dist_mirror_stale",
    "desktop_dist_mirror_file_sha256",
    "desktop_dist_mirror_release_sha256",
    "desktop_dist_mirror_plan_refresh",
    "desktop_dist_mirror_finalize_download",
    "desktop_dist_mirror_keep_set",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        // installer_art
        "desktop_dist_installer_art_render" => installer_art::op_render(payload),
        // platforms
        "desktop_dist_platforms_detect_os" => platforms::op_detect_os(payload),
        "desktop_dist_platforms_detect_arch" => platforms::op_detect_arch(payload),
        "desktop_dist_platforms_rows_for" => platforms::op_rows_for(payload),
        "desktop_dist_platforms_assets_from_checksums" => {
            platforms::op_assets_from_checksums(payload)
        }
        "desktop_dist_platforms_release_from_tag_url" => {
            platforms::op_release_from_tag_url(payload)
        }
        "desktop_dist_platforms_match_assets" => platforms::op_match_assets(payload),
        // store
        "desktop_dist_store_artifact_path" => store::op_artifact_path(payload),
        "desktop_dist_store_load_manifest" => store::op_load_manifest(payload),
        "desktop_dist_store_artifacts" => store::op_artifacts(payload),
        "desktop_dist_store_resolve_file" => store::op_resolve_file(payload),
        "desktop_dist_store_find_for_platform" => store::op_find_for_platform(payload),
        "desktop_dist_store_find_node_binary" => store::op_find_node_binary(payload),
        "desktop_dist_store_stage_node_binary" => store::op_stage_node_binary(payload),
        "desktop_dist_store_version_key" => store::op_version_key(payload),
        "desktop_dist_store_older_than_server" => store::op_older_than_server(payload),
        "desktop_dist_store_ages" => store::op_ages(payload),
        "desktop_dist_store_plan_prune" => store::op_plan_prune(payload),
        "desktop_dist_store_unlink_retired" => store::op_unlink_retired(payload),
        "desktop_dist_store_mutate_manifest" => store::op_mutate_manifest(payload),
        // mirror
        "desktop_dist_mirror_stale" => mirror::op_stale(payload),
        "desktop_dist_mirror_file_sha256" => mirror::op_file_sha256(payload),
        "desktop_dist_mirror_release_sha256" => mirror::op_release_sha256(payload),
        "desktop_dist_mirror_plan_refresh" => mirror::op_plan_refresh(payload),
        "desktop_dist_mirror_finalize_download" => mirror::op_finalize_download(payload),
        "desktop_dist_mirror_keep_set" => mirror::op_keep_set(payload),
        _ => Err(OpsError::value_error(format!(
            "unknown desktop_dist op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn op_names_complete_unique_and_prefixed() {
        let mut seen = HashSet::new();
        let mut state = RpcState::new();
        let empty = serde_json::json!({});
        for &op in OP_NAMES {
            assert!(op.starts_with("desktop_dist_"), "bad prefix: {op}");
            assert!(seen.insert(op), "duplicate op: {op}");
            if let Err(err) = dispatch(&mut state, op, &empty) {
                assert!(
                    !err.message.contains("unknown desktop_dist op"),
                    "op registered in OP_NAMES but missing in dispatch: {op}"
                );
            }
        }
        assert_eq!(OP_NAMES.len(), 71);
    }
}
