//! Pure-Rust domain operations for `lib/desktop_dist/`.

pub mod builder;
pub mod installer_art;
pub mod mirror;
pub mod platforms;
pub mod store;
pub mod winbuilder;
pub mod wintoolchain;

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
    // builder
    "desktop_dist_builder_artifact_name",
    "desktop_dist_builder_node_artifact_name",
    "desktop_dist_builder_tofu_search_source",
    "desktop_dist_builder_filter_requirements",
    "desktop_dist_builder_read_version",
    "desktop_dist_builder_sha256_file",
    "desktop_dist_builder_smoke_env",
    "desktop_dist_builder_smoke_finalize",
    "desktop_dist_builder_pack_artifact",
    "desktop_dist_builder_rust_node_prep",
    "desktop_dist_builder_rust_node_stage",
    // wintoolchain
    "desktop_dist_wintc_guest_z",
    "desktop_dist_wintc_is_provisioned",
    "desktop_dist_wintc_apt_key_patched",
    "desktop_dist_wintc_patch_apt_key",
    "desktop_dist_wintc_preloaders_present",
    "desktop_dist_wintc_strip_preloaders",
    "desktop_dist_wintc_guest_proot_argv",
    "desktop_dist_wintc_wineprefix_host_sides",
    "desktop_dist_wintc_smoke_verdict",
    "desktop_dist_wintc_verify_and_commit",
    "desktop_dist_wintc_stage_plan",
    // winbuilder
    "desktop_dist_winbuilder_deps_stamp",
    "desktop_dist_winbuilder_payload_path",
    "desktop_dist_winbuilder_render_nsi",
    "desktop_dist_winbuilder_wine_env",
    "desktop_dist_winbuilder_wstep_prepare",
    "desktop_dist_winbuilder_wstep_verify",
    "desktop_dist_winbuilder_parse_pip_config",
    "desktop_dist_winbuilder_pip_index_env",
    "desktop_dist_winbuilder_hosts_extract",
    "desktop_dist_winbuilder_hosts_write",
    "desktop_dist_winbuilder_conda_tools_cmd",
    "desktop_dist_winbuilder_tofudb_prep",
    "desktop_dist_winbuilder_tofudb_stage",
    "desktop_dist_winbuilder_tk_check",
    "desktop_dist_winbuilder_tk_graft",
    "desktop_dist_winbuilder_tofu_search_source",
    "desktop_dist_winbuilder_smoke_finalize",
    "desktop_dist_winbuilder_compile_prepare",
    "desktop_dist_winbuilder_verify_output",
    "desktop_dist_winbuilder_wrap_commit",
    "desktop_dist_winbuilder_cache_payload",
    "desktop_dist_winbuilder_winpy_check",
    "desktop_dist_winbuilder_find_tool",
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
        // builder
        "desktop_dist_builder_artifact_name" => builder::op_artifact_name(payload),
        "desktop_dist_builder_node_artifact_name" => builder::op_node_artifact_name(payload),
        "desktop_dist_builder_tofu_search_source" => builder::op_tofu_search_source(payload),
        "desktop_dist_builder_filter_requirements" => builder::op_filter_requirements(payload),
        "desktop_dist_builder_read_version" => builder::op_read_version(payload),
        "desktop_dist_builder_sha256_file" => builder::op_sha256_file(payload),
        "desktop_dist_builder_smoke_env" => builder::op_smoke_env(payload),
        "desktop_dist_builder_smoke_finalize" => builder::op_smoke_finalize(payload),
        "desktop_dist_builder_pack_artifact" => builder::op_pack_artifact(payload),
        "desktop_dist_builder_rust_node_prep" => builder::op_rust_node_prep(payload),
        "desktop_dist_builder_rust_node_stage" => builder::op_rust_node_stage(payload),
        // wintoolchain
        "desktop_dist_wintc_guest_z" => wintoolchain::op_guest_z(payload),
        "desktop_dist_wintc_is_provisioned" => wintoolchain::op_is_provisioned(payload),
        "desktop_dist_wintc_apt_key_patched" => wintoolchain::op_apt_key_patched(payload),
        "desktop_dist_wintc_patch_apt_key" => wintoolchain::op_patch_apt_key(payload),
        "desktop_dist_wintc_preloaders_present" => wintoolchain::op_preloaders_present(payload),
        "desktop_dist_wintc_strip_preloaders" => wintoolchain::op_strip_preloaders(payload),
        "desktop_dist_wintc_guest_proot_argv" => wintoolchain::op_guest_proot_argv(payload),
        "desktop_dist_wintc_wineprefix_host_sides" => {
            wintoolchain::op_wineprefix_host_sides(payload)
        }
        "desktop_dist_wintc_smoke_verdict" => wintoolchain::op_smoke_verdict(payload),
        "desktop_dist_wintc_verify_and_commit" => wintoolchain::op_verify_and_commit(payload),
        "desktop_dist_wintc_stage_plan" => wintoolchain::op_stage_plan(payload),
        // winbuilder
        "desktop_dist_winbuilder_deps_stamp" => winbuilder::op_deps_stamp(payload),
        "desktop_dist_winbuilder_payload_path" => winbuilder::op_payload_path(payload),
        "desktop_dist_winbuilder_render_nsi" => winbuilder::op_render_nsi(payload),
        "desktop_dist_winbuilder_wine_env" => winbuilder::op_wine_env(payload),
        "desktop_dist_winbuilder_wstep_prepare" => winbuilder::op_wstep_prepare(payload),
        "desktop_dist_winbuilder_wstep_verify" => winbuilder::op_wstep_verify(payload),
        "desktop_dist_winbuilder_parse_pip_config" => winbuilder::op_parse_pip_config(payload),
        "desktop_dist_winbuilder_pip_index_env" => winbuilder::op_pip_index_env(payload),
        "desktop_dist_winbuilder_hosts_extract" => winbuilder::op_hosts_extract(payload),
        "desktop_dist_winbuilder_hosts_write" => winbuilder::op_hosts_write(payload),
        "desktop_dist_winbuilder_conda_tools_cmd" => winbuilder::op_conda_tools_cmd(payload),
        "desktop_dist_winbuilder_tofudb_prep" => winbuilder::op_tofudb_prep(payload),
        "desktop_dist_winbuilder_tofudb_stage" => winbuilder::op_tofudb_stage(payload),
        "desktop_dist_winbuilder_tk_check" => winbuilder::op_tk_check(payload),
        "desktop_dist_winbuilder_tk_graft" => winbuilder::op_tk_graft(payload),
        "desktop_dist_winbuilder_tofu_search_source" => winbuilder::op_tofu_search_source(payload),
        "desktop_dist_winbuilder_smoke_finalize" => winbuilder::op_smoke_finalize(payload),
        "desktop_dist_winbuilder_compile_prepare" => winbuilder::op_compile_prepare(payload),
        "desktop_dist_winbuilder_verify_output" => winbuilder::op_verify_output(payload),
        "desktop_dist_winbuilder_wrap_commit" => winbuilder::op_wrap_commit(payload),
        "desktop_dist_winbuilder_cache_payload" => winbuilder::op_cache_payload(payload),
        "desktop_dist_winbuilder_winpy_check" => winbuilder::op_winpy_check(payload),
        "desktop_dist_winbuilder_find_tool" => winbuilder::op_find_tool(payload),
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
