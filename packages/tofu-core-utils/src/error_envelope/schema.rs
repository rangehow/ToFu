//! Runtime envelope validation and OpenAPI 3.1 schema generation.

use serde_json::{json, Map, Value};

use crate::error::CoreUtilsResult;
use crate::error_envelope::constants::{
    is_valid_kind, KINDS, OPTIONAL_ENVELOPE_FIELDS, REQUIRED_ENVELOPE_FIELDS, SEVERITIES,
};

const MAX_SAFE_JS_INT: i64 = (1_i64 << 53) - 1;

pub fn is_envelope_map(map: &Map<String, Value>) -> bool {
    let kind_ok = map
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(is_valid_kind);
    let msg_ok = map
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(|m| !m.is_empty());
    kind_ok && msg_ok
}

pub fn is_complete_envelope_map(map: &Map<String, Value>) -> bool {
    for &(field, expected_ty) in REQUIRED_ENVELOPE_FIELDS {
        let Some(val) = map.get(field) else {
            return false;
        };
        let type_ok = match expected_ty {
            "str" => val.is_string(),
            "bool" => val.is_boolean(),
            _ => false,
        };
        if !type_ok {
            return false;
        }
    }
    let kind_ok = map
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(is_valid_kind);
    let sev_ok = map
        .get("severity")
        .and_then(Value::as_str)
        .is_some_and(|s| SEVERITIES.contains(&s));
    let msg_ok = map
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(|m| !m.is_empty());
    kind_ok && sev_ok && msg_ok
}

pub fn build_typed_error_envelope_schema() -> Value {
    let mut sorted_kinds: Vec<&str> = KINDS.to_vec();
    sorted_kinds.sort_unstable();

    let mut properties = Map::new();
    for &(name, ty) in REQUIRED_ENVELOPE_FIELDS
        .iter()
        .chain(OPTIONAL_ENVELOPE_FIELDS.iter())
    {
        if ty == "str" {
            properties.insert(name.to_string(), json!({ "type": "string" }));
        }
    }

    properties.insert(
        "kind".to_string(),
        json!({ "type": "string", "enum": sorted_kinds }),
    );
    properties.insert(
        "severity".to_string(),
        json!({ "type": "string", "enum": SEVERITIES }),
    );
    properties.insert("retryable".to_string(), json!({ "type": "boolean" }));
    properties.insert("failureStage".to_string(), json!({ "type": "string" }));
    properties.insert("transportReason".to_string(), json!({ "type": "string" }));
    properties.insert("transportCause".to_string(), json!({ "type": "string" }));
    properties.insert(
        "requestBytes".to_string(),
        json!({ "type": "integer", "minimum": 0 }),
    );
    properties.insert(
        "timeoutSeconds".to_string(),
        json!({ "type": "number", "minimum": 0 }),
    );
    properties.insert(
        "origin".to_string(),
        json!({ "type": "string", "enum": ["local"] }),
    );
    properties.insert("providerReached".to_string(), json!({ "type": "boolean" }));
    properties.insert("reason".to_string(), json!({ "type": "string" }));

    let mut billing_props = Map::new();
    billing_props.insert("providerId".to_string(), json!({ "type": "string" }));
    billing_props.insert("credentialId".to_string(), json!({ "type": "string" }));
    billing_props.insert("deploymentId".to_string(), json!({ "type": "string" }));
    billing_props.insert("model".to_string(), json!({ "type": "string" }));
    billing_props.insert(
        "keyTail".to_string(),
        json!({ "type": "string", "maxLength": 4 }),
    );
    billing_props.insert("statusCode".to_string(), json!({ "type": "integer" }));
    billing_props.insert(
        "scope".to_string(),
        json!({ "type": "string", "enum": ["key", "model"] }),
    );
    billing_props.insert(
        "observedAtMs".to_string(),
        json!({ "type": "integer", "minimum": 0 }),
    );
    let mut billing_stop = Map::new();
    billing_stop.insert("type".to_string(), Value::String("object".into()));
    billing_stop.insert("properties".to_string(), Value::Object(billing_props));
    billing_stop.insert("additionalProperties".to_string(), Value::Bool(false));
    properties.insert("billingStop".to_string(), Value::Object(billing_stop));

    for field in [
        "toolSchemaTokens",
        "promptBudgetTokens",
        "totalTokens",
        "contextWindowTokens",
    ] {
        properties.insert(
            field.to_string(),
            json!({ "type": "integer", "minimum": 0, "maximum": MAX_SAFE_JS_INT }),
        );
    }

    let required: Vec<Value> = REQUIRED_ENVELOPE_FIELDS
        .iter()
        .map(|&(name, _)| Value::String(name.to_string()))
        .collect();

    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("object".into()));
    schema.insert("properties".to_string(), Value::Object(properties));
    schema.insert("required".to_string(), Value::Array(required));
    schema.insert("additionalProperties".to_string(), Value::Bool(true));
    Value::Object(schema)
}

pub fn op_is_envelope(payload: &Value) -> CoreUtilsResult<Value> {
    let ok = payload
        .get("envelope")
        .and_then(Value::as_object)
        .is_some_and(is_envelope_map);
    Ok(Value::Bool(ok))
}

pub fn op_is_complete_envelope(payload: &Value) -> CoreUtilsResult<Value> {
    let ok = payload
        .get("envelope")
        .and_then(Value::as_object)
        .is_some_and(is_complete_envelope_map);
    Ok(Value::Bool(ok))
}

pub fn op_schema() -> CoreUtilsResult<Value> {
    Ok(build_typed_error_envelope_schema())
}
