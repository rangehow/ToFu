#![forbid(unsafe_code)]
//! `overleaf_mcp` pure-Rust domain operations.

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

pub mod contract;
pub mod export;
pub mod git_ops;
pub mod git_workspace;
pub mod json_schema;
pub mod transport;
pub mod writes;

pub const OPS: &[&str] = &[
    "overleaf_mcp.contract_definition",
    "overleaf_mcp.contract_validate",
    "overleaf_mcp.compiled_main_file",
    "overleaf_mcp.transport_validate_origins",
    "overleaf_mcp.transport_extract_csrf_token",
    "overleaf_mcp.transport_output_url",
    "overleaf_mcp.transport_parse_compile_response",
    "overleaf_mcp.transport_check_same_origin",
    "overleaf_mcp.export_validate_config",
    "overleaf_mcp.export_lease_identity",
    "overleaf_mcp.export_build_manifest",
    "overleaf_mcp.export_refresh_manifest",
    "overleaf_mcp.export_prepare_read",
    "overleaf_mcp.export_build_chunk",
    "overleaf_mcp.export_build_release",
    "overleaf_mcp.git_ops_tools",
    "overleaf_mcp.git_ops_workspace_usage",
    "overleaf_mcp.git_ops_write_request",
    "overleaf_mcp.git_ops_validate_arguments",
    "overleaf_mcp.git_ops_validate_budget",
    "overleaf_mcp.git_ops_read_result",
    "overleaf_mcp.git_compute_budget",
    "overleaf_mcp.git_push_argv",
    "overleaf_mcp.git_workspace_validate_alive_record",
    "overleaf_mcp.git_workspace_update_marker",
    "overleaf_mcp.git_workspace_plan_sweep",
    "overleaf_mcp.git_worker_write_result",
    "overleaf_mcp.git_worker_auth_env",
    "overleaf_mcp.git_worker_base_env",
    "overleaf_mcp.git_worker_classify_error",
    "overleaf_mcp.writes_definition",
    "overleaf_mcp.writes_validate_path",
    "overleaf_mcp.writes_validate_invoke",
    "overleaf_mcp.writes_augment_tool",
    "overleaf_mcp.writes_build_change_entry",
    "overleaf_mcp.writes_finalize_receipt",
    "overleaf_mcp.server_export_tool_specs",
    "overleaf_mcp.server_parse_origins",
    "overleaf_mcp.server_format_error",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "contract_definition" => contract::contract_definition(payload),
        "contract_validate" => contract::contract_validate(payload),
        "compiled_main_file" => contract::compiled_main_file(payload),
        "transport_validate_origins" => transport::transport_validate_origins(payload),
        "transport_extract_csrf_token" => transport::transport_extract_csrf_token(payload),
        "transport_output_url" => transport::transport_output_url(payload),
        "transport_parse_compile_response" => transport::transport_parse_compile_response(payload),
        "transport_check_same_origin" => transport::transport_check_same_origin(payload),
        "export_validate_config" => export::export_validate_config(payload),
        "export_lease_identity" => export::export_lease_identity(payload),
        "export_build_manifest" => export::export_build_manifest(payload),
        "export_refresh_manifest" => export::export_refresh_manifest(payload),
        "export_prepare_read" => export::export_prepare_read(payload),
        "export_build_chunk" => export::export_build_chunk(payload),
        "export_build_release" => export::export_build_release(payload),
        "git_ops_tools" => git_ops::git_ops_tools(payload),
        "git_ops_workspace_usage" => git_ops::git_ops_workspace_usage(payload),
        "git_ops_write_request" => git_ops::git_ops_write_request(payload),
        "git_ops_validate_arguments" => git_ops::git_ops_validate_arguments(payload),
        "git_ops_validate_budget" => git_ops::git_ops_validate_budget(payload),
        "git_ops_read_result" => git_ops::git_ops_read_result(payload),
        "git_compute_budget" => git_ops::git_compute_budget(payload),
        "git_push_argv" => git_ops::git_push_argv(payload),
        "git_workspace_validate_alive_record" => {
            git_workspace::git_workspace_validate_alive_record(payload)
        }
        "git_workspace_update_marker" => git_workspace::git_workspace_update_marker(payload),
        "git_workspace_plan_sweep" => git_workspace::git_workspace_plan_sweep(payload),
        "git_worker_write_result" => git_workspace::git_worker_write_result(payload),
        "git_worker_auth_env" => git_workspace::git_worker_auth_env(payload),
        "git_worker_base_env" => git_workspace::git_worker_base_env(payload),
        "git_worker_classify_error" => git_workspace::git_worker_classify_error(payload),
        "writes_definition" => writes::writes_definition(payload),
        "writes_validate_path" => writes::writes_validate_path(payload),
        "writes_validate_invoke" => writes::writes_validate_invoke(payload),
        "writes_augment_tool" => writes::writes_augment_tool(payload),
        "writes_build_change_entry" => writes::writes_build_change_entry(payload),
        "writes_finalize_receipt" => writes::writes_finalize_receipt(payload),
        "server_export_tool_specs" => writes::server_export_tool_specs(payload),
        "server_parse_origins" => writes::server_parse_origins(payload),
        "server_format_error" => writes::server_format_error(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown overleaf_mcp op: {op}"
        ))),
    }
}
