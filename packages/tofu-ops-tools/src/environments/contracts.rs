#![forbid(unsafe_code)]
//! Environment contracts, canonical seals, Actor/Snapshot/spec validation, and repository keys.

use crate::environments::json_schema::{
    as_schema_i128, as_strict_i64, canonical_json, canonical_value, env_err, seal_value,
    validate_schema,
};
use crate::error::RpcResult;
use serde_json::{json, Value};
use std::sync::OnceLock;

pub const SPEC_SCHEMA_STR: &str =
    include_str!("../../../tofu-environments/tofu_environments/spec.schema.json");

pub fn spec_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(SPEC_SCHEMA_STR).expect("embedded spec.schema.json must be valid JSON")
    })
}

pub fn canonical(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::String(canonical_json(val)?))
}

pub fn seal(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::String(seal_value(val)?))
}

pub fn validate_actor(payload: &Value) -> RpcResult<Value> {
    let owner_id = payload
        .get("owner_id")
        .and_then(as_strict_i64)
        .filter(|&id| id > 0)
        .ok_or_else(|| env_err("owner_required", "Authenticated owner is required", false))?;
    let tenant_id = payload
        .get("tenant_id")
        .and_then(Value::as_str)
        .ok_or_else(|| env_err("invalid_scope", "Tenant identity is too long", false))?;
    if tenant_id.chars().count() > 128 {
        return Err(env_err(
            "invalid_scope",
            "Tenant identity is too long",
            false,
        ));
    }
    let scope = seal_value(&json!([tenant_id, owner_id]))?;
    Ok(json!({ "scope": scope }))
}

pub fn validate_snapshot(payload: &Value) -> RpcResult<Value> {
    let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "waiting" | "ready" | "failed") {
        return Err(env_err(
            "provider_protocol",
            "Invalid provider status",
            false,
        ));
    }
    let connection = payload.get("connection").unwrap_or(&Value::Null);
    canonical_json(connection)?;
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    if message.chars().count() > 2048 {
        return Err(env_err(
            "provider_protocol",
            "Provider message exceeds bound",
            false,
        ));
    }
    Ok(json!({ "ok": true }))
}

pub fn validate_spec_value(value: &Value) -> RpcResult<Value> {
    if !validate_schema(value, spec_schema(), None) {
        return Err(env_err(
            "invalid_spec",
            "Environment specification does not match API v1",
            false,
        ));
    }
    // Enforce 256 KiB bound and produce canonical sorted-key JSON value.
    canonical_json(value)?;
    let clean = canonical_value(value);
    let workspace = clean.get("workspace").and_then(Value::as_object);
    let gpu_count = workspace
        .and_then(|w| w.get("gpu_count"))
        .and_then(as_schema_i128)
        .unwrap_or(0);
    let gpu_type = workspace
        .and_then(|w| w.get("gpu_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if gpu_count != 0 && gpu_type.is_empty() {
        return Err(env_err(
            "invalid_spec",
            "GPU type is required when requesting GPUs",
            false,
        ));
    }
    Ok(clean)
}

pub fn validate_spec(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    validate_spec_value(value)
}

pub fn repo_key(payload: &Value) -> RpcResult<Value> {
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let op_id = payload
        .get("operation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let len = op_id.chars().count();
    if len == 0 || len > 128 {
        return Err(env_err(
            "invalid_operation",
            "Invalid operation identifier",
            false,
        ));
    }
    Ok(Value::String(format!("{scope}:{op_id}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> Value {
        json!({
            "profile": "project_development",
            "project": "example",
            "image": {
                "base": "base:1",
                "name": "example",
                "instructions": "RUN true"
            },
            "workspace": {
                "name": "dev",
                "cpu": 2,
                "memory_gib": 4
            }
        })
    }

    #[test]
    fn actor_validation_and_scope() {
        let ok = validate_actor(&json!({"owner_id": 11, "tenant_id": "t"})).unwrap();
        assert_eq!(ok["scope"].as_str().unwrap().len(), 64);
        assert_eq!(
            validate_actor(&json!({"owner_id": 0, "tenant_id": ""}))
                .unwrap_err()
                .code
                .as_deref(),
            Some("owner_required")
        );
        assert_eq!(
            validate_actor(&json!({"owner_id": true, "tenant_id": ""}))
                .unwrap_err()
                .code
                .as_deref(),
            Some("owner_required")
        );
        assert_eq!(
            validate_actor(&json!({"owner_id": 1, "tenant_id": "x".repeat(129)}))
                .unwrap_err()
                .code
                .as_deref(),
            Some("invalid_scope")
        );
    }

    #[test]
    fn spec_validation_enforces_schema_and_gpu_type() {
        assert!(validate_spec_value(&sample_spec()).is_ok());

        let mut bad_gpu = sample_spec();
        bad_gpu["workspace"]["gpu_count"] = json!(1);
        let err = validate_spec_value(&bad_gpu).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("invalid_spec"));
        assert!(err.message.contains("GPU type"));

        let mut extra = sample_spec();
        extra["extra"] = json!(true);
        assert_eq!(
            validate_spec_value(&extra).unwrap_err().code.as_deref(),
            Some("invalid_spec")
        );
    }

    #[test]
    fn repo_key_validates_bounds() {
        assert_eq!(
            repo_key(&json!({"scope": "abc", "operation_id": "op1"})).unwrap(),
            "abc:op1"
        );
        assert_eq!(
            repo_key(&json!({"scope": "abc", "operation_id": ""}))
                .unwrap_err()
                .code
                .as_deref(),
            Some("invalid_operation")
        );
    }
}
