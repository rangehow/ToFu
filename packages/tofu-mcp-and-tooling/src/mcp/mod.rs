//! MCP pure-Rust domain module (naming, transport, registry, config migration,
//! tool search, progressive wrappers, health probe, connector guidance, queue policy,
//! updates, browser credentials, project/doc display cache, client errors & vendoring).

pub mod guidance_health_queue;
pub mod names_errors_vendor;
pub mod registry_and_config;
pub mod search_and_progressive;
pub mod types_and_transport;
pub mod updates_and_credentials;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct McpState {
    pub display_cache: names_errors_vendor::DisplayNameCache,
}

pub const OPS: &[&str] = &[
    // types_and_transport
    "mcp_make_namespaced_name",
    "mcp_namespaced_tool_names",
    "mcp_parse_namespaced_name",
    "mcp_normalize_transport",
    "mcp_is_stdio",
    "mcp_stdio_command",
    "mcp_redact_url",
    "mcp_scrub_text",
    "mcp_redact_config",
    "mcp_header_env_keys",
    "mcp_resolve_template_string",
    "mcp_validate_declarations",
    "mcp_encode_document",
    "mcp_decode_document",
    "mcp_project_live_schemas",
    "mcp_bounded_content_blocks",
    "mcp_extract_image_contents",
    // registry_and_config
    "mcp_builtin_catalog",
    "mcp_parse_bundle_catalog",
    "mcp_obtain_credential_spec",
    "mcp_reviewed_read_only_tools",
    "mcp_build_server_config",
    "mcp_migrate_stale_entries",
    "mcp_parse_bundle_launchers",
    // search_and_progressive
    "mcp_canonical_schema_hash",
    "mcp_iter_terms",
    "mcp_query_profile",
    "mcp_selection_scope_id",
    "mcp_recent_conversation_tool_names",
    "mcp_catalog_snapshot_fingerprint",
    "mcp_catalog_search_text_by_name",
    "mcp_build_catalog_index_data",
    "mcp_apply_query_phrase_boosts",
    "mcp_expand_bundles_and_deps",
    "mcp_select_active_tool_names",
    "mcp_compact_schema",
    "mcp_progressive_search",
    "mcp_progressive_validate_call",
    // guidance_health_queue
    "mcp_health_probe_constants",
    "mcp_validate_health_probe",
    "mcp_classify_probe_result",
    "mcp_connector_named_entries",
    "mcp_connector_search_evidence",
    "mcp_connector_for_document_url",
    "mcp_document_link_guidance",
    "mcp_queue_policy_is_hope",
    "mcp_queue_policy_classify_tool",
    // updates_and_credentials
    "mcp_compare_versions",
    "mcp_parse_version_valid",
    "mcp_parse_package_ref",
    "mcp_build_updated_args",
    "mcp_eval_server_update",
    "mcp_browser_fingerprint",
    "mcp_browser_session_like",
    "mcp_browser_header_pairs",
    "mcp_browser_usable",
    "mcp_browser_host",
    "mcp_browser_same_site",
    "mcp_browser_normalized",
    "mcp_browser_bindings_for",
    "mcp_browser_learning_candidates",
    "mcp_browser_match_request",
    "mcp_browser_bindings_from_matches",
    "mcp_browser_value",
    "mcp_browser_failure_notice",
    // names_errors_vendor
    "mcp_names_get_project_name",
    "mcp_names_set_project_name",
    "mcp_names_get_doc_title",
    "mcp_names_set_doc_title",
    "mcp_names_get_project_url",
    "mcp_names_get_doc_url",
    "mcp_names_clear",
    "mcp_names_ingest",
    "mcp_names_safe_base",
    "mcp_names_extract_doc_id",
    "mcp_classify_error",
    "mcp_format_connect_error",
    "mcp_stderr_tail_text",
    "mcp_launcher_install_hint",
    "mcp_vendor_egress_identity",
    "mcp_vendor_is_index_unreachable",
    "mcp_vendor_excluded_dir",
    "mcp_vendor_excluded_file",
    "mcp_vendor_snapshot_diff",
    "mcp_vendor_exact_pin_exemptions",
];

pub fn dispatch(state: &mut McpState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "mcp_make_namespaced_name" => types_and_transport::op_make_namespaced_name(payload),
        "mcp_namespaced_tool_names" => types_and_transport::op_namespaced_tool_names(payload),
        "mcp_parse_namespaced_name" => types_and_transport::op_parse_namespaced_name(payload),
        "mcp_normalize_transport" => types_and_transport::op_normalize_transport(payload),
        "mcp_is_stdio" => types_and_transport::op_is_stdio(payload),
        "mcp_stdio_command" => types_and_transport::op_stdio_command(payload),
        "mcp_redact_url" => types_and_transport::op_redact_url(payload),
        "mcp_scrub_text" => types_and_transport::op_scrub_text(payload),
        "mcp_redact_config" => types_and_transport::op_redact_config(payload),
        "mcp_header_env_keys" => types_and_transport::op_header_env_keys(payload),
        "mcp_resolve_template_string" => types_and_transport::op_resolve_template_string(payload),
        "mcp_validate_declarations" => types_and_transport::op_validate_declarations(payload),
        "mcp_encode_document" => types_and_transport::op_encode_document(payload),
        "mcp_decode_document" => types_and_transport::op_decode_document(payload),
        "mcp_project_live_schemas" => types_and_transport::op_project_live_schemas(payload),
        "mcp_bounded_content_blocks" => types_and_transport::op_bounded_content_blocks(payload),
        "mcp_extract_image_contents" => types_and_transport::op_extract_image_contents(payload),

        "mcp_builtin_catalog" => registry_and_config::op_builtin_catalog(payload),
        "mcp_parse_bundle_catalog" => registry_and_config::op_parse_bundle_catalog(payload),
        "mcp_obtain_credential_spec" => registry_and_config::op_obtain_credential_spec(payload),
        "mcp_reviewed_read_only_tools" => registry_and_config::op_reviewed_read_only_tools(payload),
        "mcp_build_server_config" => registry_and_config::op_build_server_config(payload),
        "mcp_migrate_stale_entries" => registry_and_config::op_migrate_stale_entries(payload),
        "mcp_parse_bundle_launchers" => registry_and_config::op_parse_bundle_launchers(payload),

        "mcp_canonical_schema_hash" => search_and_progressive::op_canonical_schema_hash(payload),
        "mcp_iter_terms" => search_and_progressive::op_iter_terms(payload),
        "mcp_query_profile" => search_and_progressive::op_query_profile(payload),
        "mcp_selection_scope_id" => search_and_progressive::op_selection_scope_id(payload),
        "mcp_recent_conversation_tool_names" => {
            search_and_progressive::op_recent_conversation_tool_names(payload)
        }
        "mcp_catalog_snapshot_fingerprint" => {
            search_and_progressive::op_catalog_snapshot_fingerprint(payload)
        }
        "mcp_catalog_search_text_by_name" => {
            search_and_progressive::op_catalog_search_text_by_name(payload)
        }
        "mcp_build_catalog_index_data" => {
            search_and_progressive::op_build_catalog_index_data(payload)
        }
        "mcp_apply_query_phrase_boosts" => {
            search_and_progressive::op_apply_query_phrase_boosts(payload)
        }
        "mcp_expand_bundles_and_deps" => {
            search_and_progressive::op_expand_bundles_and_deps(payload)
        }
        "mcp_select_active_tool_names" => {
            search_and_progressive::op_select_active_tool_names(payload)
        }
        "mcp_compact_schema" => search_and_progressive::op_compact_schema(payload),
        "mcp_progressive_search" => search_and_progressive::op_progressive_search(payload),
        "mcp_progressive_validate_call" => {
            search_and_progressive::op_progressive_validate_call(payload)
        }

        "mcp_health_probe_constants" => guidance_health_queue::op_health_probe_constants(),
        "mcp_validate_health_probe" => guidance_health_queue::op_validate_health_probe(payload),
        "mcp_classify_probe_result" => guidance_health_queue::op_classify_probe_result(payload),
        "mcp_connector_named_entries" => guidance_health_queue::op_connector_named_entries(payload),
        "mcp_connector_search_evidence" => {
            guidance_health_queue::op_connector_search_evidence(payload)
        }
        "mcp_connector_for_document_url" => {
            guidance_health_queue::op_connector_for_document_url(payload)
        }
        "mcp_document_link_guidance" => guidance_health_queue::op_document_link_guidance(payload),
        "mcp_queue_policy_is_hope" => guidance_health_queue::op_queue_policy_is_hope(payload),
        "mcp_queue_policy_classify_tool" => {
            guidance_health_queue::op_queue_policy_classify_tool(payload)
        }

        "mcp_compare_versions" => updates_and_credentials::op_compare_versions(payload),
        "mcp_parse_version_valid" => updates_and_credentials::op_parse_version_valid(payload),
        "mcp_parse_package_ref" => updates_and_credentials::op_parse_package_ref(payload),
        "mcp_build_updated_args" => updates_and_credentials::op_build_updated_args(payload),
        "mcp_eval_server_update" => updates_and_credentials::op_eval_server_update(payload),
        "mcp_browser_fingerprint" => updates_and_credentials::op_browser_fingerprint(payload),
        "mcp_browser_session_like" => updates_and_credentials::op_browser_session_like(payload),
        "mcp_browser_header_pairs" => updates_and_credentials::op_browser_header_pairs(payload),
        "mcp_browser_usable" => updates_and_credentials::op_browser_usable(payload),
        "mcp_browser_host" => updates_and_credentials::op_browser_host(payload),
        "mcp_browser_same_site" => updates_and_credentials::op_browser_same_site(payload),
        "mcp_browser_normalized" => updates_and_credentials::op_browser_normalized(payload),
        "mcp_browser_bindings_for" => updates_and_credentials::op_browser_bindings_for(payload),
        "mcp_browser_learning_candidates" => {
            updates_and_credentials::op_browser_learning_candidates(payload)
        }
        "mcp_browser_match_request" => updates_and_credentials::op_browser_match_request(payload),
        "mcp_browser_bindings_from_matches" => {
            updates_and_credentials::op_browser_bindings_from_matches(payload)
        }
        "mcp_browser_value" => updates_and_credentials::op_browser_value(payload),
        "mcp_browser_failure_notice" => updates_and_credentials::op_browser_failure_notice(payload),

        "mcp_names_get_project_name" => {
            names_errors_vendor::op_names_get_project_name(&mut state.display_cache, payload)
        }
        "mcp_names_set_project_name" => {
            names_errors_vendor::op_names_set_project_name(&mut state.display_cache, payload)
        }
        "mcp_names_get_doc_title" => {
            names_errors_vendor::op_names_get_doc_title(&mut state.display_cache, payload)
        }
        "mcp_names_set_doc_title" => {
            names_errors_vendor::op_names_set_doc_title(&mut state.display_cache, payload)
        }
        "mcp_names_get_project_url" => {
            names_errors_vendor::op_names_get_project_url(&mut state.display_cache, payload)
        }
        "mcp_names_get_doc_url" => {
            names_errors_vendor::op_names_get_doc_url(&mut state.display_cache, payload)
        }
        "mcp_names_clear" => names_errors_vendor::op_names_clear(&mut state.display_cache, payload),
        "mcp_names_ingest" => {
            names_errors_vendor::op_names_ingest(&mut state.display_cache, payload)
        }
        "mcp_names_safe_base" => names_errors_vendor::op_names_safe_base(payload),
        "mcp_names_extract_doc_id" => names_errors_vendor::op_names_extract_doc_id(payload),
        "mcp_classify_error" => names_errors_vendor::op_classify_error(payload),
        "mcp_format_connect_error" => names_errors_vendor::op_format_connect_error(payload),
        "mcp_stderr_tail_text" => names_errors_vendor::op_stderr_tail_text(payload),
        "mcp_launcher_install_hint" => names_errors_vendor::op_launcher_install_hint(payload),
        "mcp_vendor_egress_identity" => names_errors_vendor::op_vendor_egress_identity(payload),
        "mcp_vendor_is_index_unreachable" => {
            names_errors_vendor::op_vendor_is_index_unreachable(payload)
        }
        "mcp_vendor_excluded_dir" => names_errors_vendor::op_vendor_excluded_dir(payload),
        "mcp_vendor_excluded_file" => names_errors_vendor::op_vendor_excluded_file(payload),
        "mcp_vendor_snapshot_diff" => names_errors_vendor::op_vendor_snapshot_diff(payload),
        "mcp_vendor_exact_pin_exemptions" => {
            names_errors_vendor::op_vendor_exact_pin_exemptions(payload)
        }
        _ => Err(RpcError::value_error(format!("unknown mcp op: {op}"))),
    }
}
