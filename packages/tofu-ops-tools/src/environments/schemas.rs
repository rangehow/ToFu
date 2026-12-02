#![forbid(unsafe_code)]
//! Provider-neutral tool schemas, MCP schema filtering/validation, and host adapter metadata.

use crate::environments::contracts::spec_schema;
use crate::environments::json_schema::{
    as_schema_i128, canonical_json, canonical_value, env_err, seal_value, validate_schema,
};
use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

pub const JOB_SCHEMA_STR: &str =
    include_str!("../../../tofu-environments/tofu_environments/job.schema.json");

pub fn job_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(JOB_SCHEMA_STR).expect("embedded job.schema.json must be valid JSON")
    })
}

fn stripped_schema(schema: &Value) -> Value {
    let mut clone = schema.clone();
    if let Value::Object(ref mut m) = clone {
        m.shift_remove("$schema");
    }
    clone
}

fn function_tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }
        }
    })
}

pub fn build_tool_schemas() -> Vec<Value> {
    let spec_s = stripped_schema(spec_schema());
    let job_s = stripped_schema(job_schema());
    let bounded_str = json!({"type": "string", "minLength": 1, "maxLength": 128});
    let plan_hash = json!({"type": "string", "pattern": "^[a-f0-9]{64}$"});

    let submit_props = json!({
        "operation_id": bounded_str,
        "plan_hash": plan_hash,
        "plan": {
            "type": "object",
            "additionalProperties": false,
            "required": ["scope", "project_root", "provider", "spec", "admission"],
            "properties": {
                "scope": bounded_str,
                "project_root": {"type": "string"},
                "provider": bounded_str,
                "spec": job_s,
                "admission": {"type": "object"}
            }
        }
    });

    vec![
        function_tool(
            "environment_providers",
            "List installed environment providers without starting a daemon or authenticating.",
            json!({}),
            &[],
        ),
        function_tool(
            "environment_catalog",
            "Read available base-image references, revisions, queue names and provider constraints before planning. Authentication is owner-bound; this creates no resource.",
            json!({
                "provider": bounded_str,
                "project": bounded_str,
                "query": {"type": "string", "maxLength": 256}
            }),
            &["provider", "project"],
        ),
        function_tool(
            "environment_plan",
            "Validate and seal a provider-neutral image/workspace plan. Returns exact resource and build scope; creates no external resource. Profiles support deploying Tofu or project development/training. Supply explicit CPU/memory and owned project.",
            json!({
                "provider": bounded_str,
                "request_id": bounded_str,
                "spec": spec_s
            }),
            &["provider", "request_id", "spec"],
        ),
        function_tool(
            "environment_apply",
            "Apply the next stage of an immutable environment plan under exact write approval. May build an image or allocate a workspace; use the plan returned by environment_plan. Repeated or uncertain writes are never blindly resubmitted.",
            json!({
                "operation_id": bounded_str,
                "plan_hash": plan_hash,
                "plan": {
                    "type": "object",
                    "required": ["provider", "spec", "evidence", "project_root", "scope"],
                    "properties": {
                        "provider": bounded_str,
                        "spec": spec_s,
                        "evidence": {"type": "object"},
                        "project_root": {"type": "string"},
                        "scope": {"type": "string"}
                    },
                    "additionalProperties": false
                }
            }),
            &["operation_id", "plan_hash", "plan"],
        ),
        function_tool(
            "environment_status",
            "Read image/workspace progress and reconcile uncertain results without creating resources. When next_action=apply, request the approved next stage. Ready requires provider-specific readiness evidence.",
            json!({"operation_id": bounded_str}),
            &["operation_id"],
        ),
        function_tool(
            "compute_catalog",
            "Read actor-bound compute queues, resource capacity and provider option schemas without planning or allocating. Availability is a temporary observation, not admission.",
            json!({"provider": bounded_str}),
            &["provider"],
        ),
        function_tool(
            "compute_plan",
            "Validate and seal a bounded batch job with an installed actor-bound compute provider. No resource is allocated. Source identity, command, resources and cost limits are explicit.",
            json!({
                "provider": bounded_str,
                "request_id": bounded_str,
                "spec": job_s
            }),
            &["provider", "request_id", "spec"],
        ),
        function_tool(
            "compute_submit",
            "Submit the exact approved compute plan once. Uncertain results are reconciled through compute_status; never replay a submission with a new request ID.",
            submit_props.clone(),
            &["operation_id", "plan_hash", "plan"],
        ),
        function_tool(
            "compute_status",
            "Read scoped batch job status or reconcile unknown submission without allocation. Success requires a proven zero exit code.",
            json!({"operation_id": bounded_str}),
            &["operation_id"],
        ),
        function_tool(
            "compute_collect",
            "Collect declared outputs from an owned proven-successful job into a fresh private directory in the active project. Returns file sizes and SHA256 receipts; does not allocate compute or resubmit jobs.",
            json!({"operation_id": bounded_str}),
            &["operation_id"],
        ),
        function_tool(
            "compute_cancel",
            "Request cancellation of the exact approved owned job. An acknowledgement is not terminal proof; follow compute_status. Unknown stop outcomes are not replayed.",
            submit_props,
            &["operation_id", "plan_hash", "plan"],
        ),
    ]
}

pub fn tool_schemas(_payload: &Value) -> RpcResult<Value> {
    Ok(Value::Array(build_tool_schemas()))
}

fn filter_mcp_rows(has_env: bool, has_job: bool, has_project_root: bool) -> Vec<Value> {
    build_tool_schemas()
        .into_iter()
        .filter(|row| {
            let name = row["function"]["name"].as_str().unwrap_or("");
            if name == "environment_providers" {
                return false;
            }
            if name.starts_with("environment_") && !has_env {
                return false;
            }
            if name.starts_with("compute_") && !has_job {
                return false;
            }
            if name == "compute_collect" && !has_project_root {
                return false;
            }
            true
        })
        .collect()
}

pub fn mcp_filter_schemas(payload: &Value) -> RpcResult<Value> {
    let has_env = payload
        .get("has_env_service")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_job = payload
        .get("has_job_service")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_project = payload
        .get("has_project_root")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Value::Array(filter_mcp_rows(has_env, has_job, has_project)))
}

pub fn mcp_validate_invoke(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = payload.get("arguments").unwrap_or(&Value::Null);
    let has_env = payload
        .get("has_env_service")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_job = payload
        .get("has_job_service")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_project = payload
        .get("has_project_root")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let schemas = filter_mcp_rows(has_env, has_job, has_project);
    let Some(tool) = schemas
        .iter()
        .find(|row| row["function"]["name"].as_str() == Some(name))
    else {
        return Err(env_err(
            "tool_unavailable",
            "Operation is not configured for this MCP binding",
            false,
        ));
    };

    canonical_json(arguments)?;
    let params_schema = &tool["function"]["parameters"];
    if !validate_schema(arguments, params_schema, None) {
        return Err(env_err(
            "invalid_arguments",
            "Arguments do not match the declared operation",
            false,
        ));
    }
    let args = canonical_value(arguments);
    let is_write = matches!(
        name,
        "environment_apply" | "compute_submit" | "compute_cancel"
    );
    if is_write {
        let plan = args.get("plan").unwrap_or(&Value::Null);
        let plan_hash = args.get("plan_hash").and_then(Value::as_str).unwrap_or("");
        if seal_value(plan)? != plan_hash {
            return Err(env_err(
                "approval_scope_changed",
                "Preview does not match the sealed plan",
                false,
            ));
        }
    }
    let service_kind = if name.starts_with("compute_") {
        "job"
    } else {
        "environment"
    };
    Ok(json!({
        "args": args,
        "is_write": is_write,
        "service_kind": service_kind
    }))
}

pub fn host_capacity_defaults(payload: &Value) -> RpcResult<Value> {
    // Match Python: disk = max(1, observation.disk_free_mb or 4) * 1048576
    let mb_val = match payload.get("disk_free_mb") {
        None | Some(Value::Null) => 4_i128,
        Some(v) => {
            if let Some(i) = as_schema_i128(v) {
                if i == 0 {
                    4
                } else {
                    i.max(1)
                }
            } else if let Some(f) = v.as_f64().filter(|f| f.is_finite()) {
                if f == 0.0 {
                    4
                } else {
                    (f.max(1.0)) as i128
                }
            } else {
                4
            }
        }
    };
    let disk = mb_val * 1_048_576_i128;
    let byte_limit = (disk / 4).max(1);
    let file_limit = (disk / 8192).clamp(1, 1_000_000);
    let mut out = Map::new();
    out.insert("output_limit".to_string(), json!(67_108_864));
    out.insert("context_byte_limit".to_string(), json!(byte_limit as i64));
    out.insert("context_file_limit".to_string(), json!(file_limit as i64));
    Ok(Value::Object(out))
}

pub fn host_filter_schemas(payload: &Value) -> RpcResult<Value> {
    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(as_schema_i128)
        .unwrap_or(0);
    if owner_user_id <= 0 {
        return Ok(Value::Array(vec![]));
    }
    let env_ready = payload
        .get("env_ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let jobs_ready = payload
        .get("jobs_ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let project_ready = payload
        .get("project_ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prefix = payload.get("prefix").and_then(Value::as_str);

    let rows: Vec<Value> = build_tool_schemas()
        .into_iter()
        .filter(|row| {
            let name = row["function"]["name"].as_str().unwrap_or("");
            let allowed = if name == "environment_providers" {
                true
            } else if name.starts_with("environment_") {
                env_ready
            } else if name.starts_with("compute_") {
                jobs_ready && (name != "compute_collect" || project_ready)
            } else {
                false
            };
            if !allowed {
                return false;
            }
            prefix.is_none_or(|p| name.starts_with(p))
        })
        .collect();
    Ok(Value::Array(rows))
}

pub fn host_tool_specs(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "environments" => Ok(json!({
            "name": "environments",
            "provides": [
                "environment_providers",
                "environment_catalog",
                "environment_plan",
                "environment_apply",
                "environment_status"
            ],
            "category": "environments",
            "description": "Optional configured image/workspace provisioning",
            "gate": "config.plugins: environments; trusted provider configuration",
            "write_tools": ["environment_apply"],
            "confirmation_tools": ["environment_apply"],
            "auto_approval_tools": ["environment_apply"],
            "cacheable_tools": [],
            "discovery_policy": "searchable",
            "timeout_ms_by_name": {
                "environment_providers": 10000,
                "environment_catalog": 90000,
                "environment_plan": 900000,
                "environment_apply": 3600000,
                "environment_status": 180000
            }
        })),
        "compute" => Ok(json!({
            "name": "compute",
            "provides": [
                "compute_catalog",
                "compute_plan",
                "compute_submit",
                "compute_status",
                "compute_cancel",
                "compute_collect"
            ],
            "category": "compute",
            "description": "Optional configured remote batch compute",
            "gate": "config.plugins: compute; trusted provider configuration",
            "write_tools": ["compute_submit", "compute_cancel"],
            "confirmation_tools": ["compute_submit", "compute_cancel"],
            "auto_approval_tools": ["compute_submit", "compute_cancel"],
            "cacheable_tools": [],
            "discovery_policy": "searchable",
            "timeout_ms_by_name": {
                "compute_catalog": 90000,
                "compute_plan": 180000,
                "compute_submit": 900000,
                "compute_status": 180000,
                "compute_cancel": 180000,
                "compute_collect": 900000
            }
        })),
        _ => Err(RpcError::value_error(format!(
            "unknown host tool spec kind: {kind}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_schemas_emits_all_eleven_tools_without_dollar_schema() {
        let tools = build_tool_schemas();
        assert_eq!(tools.len(), 11);
        let plan = tools
            .iter()
            .find(|t| t["function"]["name"] == "environment_plan")
            .unwrap();
        assert!(plan["function"]["parameters"]["properties"]["spec"]
            .get("$schema")
            .is_none());
        let job_plan = tools
            .iter()
            .find(|t| t["function"]["name"] == "compute_plan")
            .unwrap();
        assert!(job_plan["function"]["parameters"]["properties"]["spec"]
            .get("$schema")
            .is_none());
    }

    #[test]
    fn capacity_defaults_ignore_host_memory_and_handle_missing() {
        let small = host_capacity_defaults(&json!({"disk_free_mb": 16})).unwrap();
        let missing = host_capacity_defaults(&json!({"disk_free_mb": null})).unwrap();
        assert_eq!(small["output_limit"], 67_108_864);
        assert_eq!(small["context_byte_limit"], 4 * 1_048_576);
        assert_eq!(missing["context_byte_limit"], 1_048_576);
    }

    #[test]
    fn host_and_mcp_filter_schemas_respect_gating() {
        assert_eq!(
            host_filter_schemas(
                &json!({"owner_user_id": 0, "env_ready": true, "jobs_ready": true})
            )
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
            0
        );
        let base = host_filter_schemas(
            &json!({"owner_user_id": 1, "env_ready": false, "jobs_ready": false}),
        )
        .unwrap();
        assert_eq!(base.as_array().unwrap().len(), 1);
        assert_eq!(base[0]["function"]["name"], "environment_providers");

        let mcp_none = mcp_filter_schemas(
            &json!({"has_env_service": false, "has_job_service": false, "has_project_root": false}),
        )
        .unwrap();
        assert_eq!(mcp_none.as_array().unwrap().len(), 0);
    }
}
