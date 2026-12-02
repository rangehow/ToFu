#![forbid(unsafe_code)]
//! `environments` pure-Rust domain operations.

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

pub mod capacity;
pub mod contracts;
pub mod docker;
pub mod jobs;
pub(crate) mod json_schema;
pub mod schemas;
pub mod service;

pub const OPS: &[&str] = &[
    "environments.queue_resources",
    "environments.canonical",
    "environments.seal",
    "environments.validate_actor",
    "environments.validate_snapshot",
    "environments.validate_spec",
    "environments.repo_key",
    "environments.tool_schemas",
    "environments.mcp_filter_schemas",
    "environments.mcp_validate_invoke",
    "environments.host_capacity_defaults",
    "environments.host_filter_schemas",
    "environments.host_tool_specs",
    "environments.docker_parse_catalog",
    "environments.docker_validate",
    "environments.docker_image_tag",
    "environments.docker_prepare_build",
    "environments.docker_check_owned_labels",
    "environments.docker_workspace_argv",
    "environments.docker_parse_workspace_status",
    "environments.docker_validate_probe_payload",
    "environments.docker_reconcile_phase",
    "environments.service_validate_catalog",
    "environments.service_plan_record",
    "environments.service_verify_record",
    "environments.service_apply_transition",
    "environments.service_status_transition",
    "environments.service_view",
    "environments.job_validate_spec",
    "environments.job_validate_reference",
    "environments.job_validate_catalog",
    "environments.job_verify_record",
    "environments.job_plan_record",
    "environments.job_transition_submit",
    "environments.job_transition_cancel",
    "environments.job_transition_progress_cancel",
    "environments.job_reconcile_reference",
    "environments.job_status_transition",
    "environments.job_validate_outputs_receipt",
    "environments.job_view",
    "environments.job_source_validate_request",
    "environments.job_source_validate_entries",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "queue_resources" => capacity::queue_resources(payload),
        "canonical" => contracts::canonical(payload),
        "seal" => contracts::seal(payload),
        "validate_actor" => contracts::validate_actor(payload),
        "validate_snapshot" => contracts::validate_snapshot(payload),
        "validate_spec" => contracts::validate_spec(payload),
        "repo_key" => contracts::repo_key(payload),
        "tool_schemas" => schemas::tool_schemas(payload),
        "mcp_filter_schemas" => schemas::mcp_filter_schemas(payload),
        "mcp_validate_invoke" => schemas::mcp_validate_invoke(payload),
        "host_capacity_defaults" => schemas::host_capacity_defaults(payload),
        "host_filter_schemas" => schemas::host_filter_schemas(payload),
        "host_tool_specs" => schemas::host_tool_specs(payload),
        "docker_parse_catalog" => docker::docker_parse_catalog(payload),
        "docker_validate" => docker::docker_validate(payload),
        "docker_image_tag" => docker::docker_image_tag(payload),
        "docker_prepare_build" => docker::docker_prepare_build(payload),
        "docker_check_owned_labels" => docker::docker_check_owned_labels(payload),
        "docker_workspace_argv" => docker::docker_workspace_argv(payload),
        "docker_parse_workspace_status" => docker::docker_parse_workspace_status(payload),
        "docker_validate_probe_payload" => docker::docker_validate_probe_payload(payload),
        "docker_reconcile_phase" => docker::docker_reconcile_phase(payload),
        "service_validate_catalog" => service::service_validate_catalog(payload),
        "service_plan_record" => service::service_plan_record(payload),
        "service_verify_record" => service::service_verify_record(payload),
        "service_apply_transition" => service::service_apply_transition(payload),
        "service_status_transition" => service::service_status_transition(payload),
        "service_view" => service::service_view(payload),
        "job_validate_spec" => jobs::job_validate_spec(payload),
        "job_validate_reference" => jobs::job_validate_reference(payload),
        "job_validate_catalog" => jobs::job_validate_catalog(payload),
        "job_verify_record" => jobs::job_verify_record(payload),
        "job_plan_record" => jobs::job_plan_record(payload),
        "job_transition_submit" => jobs::job_transition_submit(payload),
        "job_transition_cancel" => jobs::job_transition_cancel(payload),
        "job_transition_progress_cancel" => jobs::job_transition_progress_cancel(payload),
        "job_reconcile_reference" => jobs::job_reconcile_reference(payload),
        "job_status_transition" => jobs::job_status_transition(payload),
        "job_validate_outputs_receipt" => jobs::job_validate_outputs_receipt(payload),
        "job_view" => jobs::job_view(payload),
        "job_source_validate_request" => jobs::job_source_validate_request(payload),
        "job_source_validate_entries" => jobs::job_source_validate_entries(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown environments op: {op}"
        ))),
    }
}
