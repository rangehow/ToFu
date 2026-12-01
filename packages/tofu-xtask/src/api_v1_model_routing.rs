//! `contracts/api_v1_model_routing.yaml` + `contracts/model_routing_v2.schema.json`
//! + `contracts/provider_offering_recipe_v1.schema.json`
//! + `lib/model_info/model_inference_defaults.json`
//!
//! Renders the server validator, browser TypeScript mirror, and boot-pinned inference defaults:
//!
//! - `lib/generated_api_v1_model_routing.py`
//! - `frontend/src/api/api-v1-model-routing.generated.ts`
//! - `lib/model_routing/generated_inference_defaults.py`

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::json::{field, object, string, truthy, Object};
use crate::python::{
    load_yaml_unique, python_json_compact, python_json_pretty_sorted, python_pformat,
    python_string, splitlines_keepends,
};

pub const CONTRACT: &str = "contracts/api_v1_model_routing.yaml";
pub const ENTITY_SCHEMA: &str = "contracts/model_routing_v2.schema.json";
pub const RECIPE_SCHEMA: &str = "contracts/provider_offering_recipe_v1.schema.json";
pub const INFERENCE_DEFAULTS_SOURCE: &str = "lib/model_info/model_inference_defaults.json";

pub const PYTHON_OUTPUT: &str = "lib/generated_api_v1_model_routing.py";
pub const TYPESCRIPT_OUTPUT: &str = "frontend/src/api/api-v1-model-routing.generated.ts";
pub const INFERENCE_DEFAULTS_OUTPUT: &str = "lib/model_routing/generated_inference_defaults.py";

pub const CONTRACT_ID: &str = "tofu.api-v1-model-routing/v1";
pub const ROUTES_BLUEPRINT: &str = "routes.api_v1.providers:api_v1_providers_bp";

const HTTP_METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];
const LOCAL_REF_PREFIX: &str = "#/components/schemas/";
const EXTERNAL_DEF_PREFIX: &str = "./model_routing_v2.schema.json#/$defs/";
const EXTERNAL_DOCUMENT_REF: &str = "./model_routing_v2.schema.json";
const RECIPE_PROPERTY_PREFIX: &str = "./provider_offering_recipe_v1.schema.json#/properties/";
const RECIPE_METADATA_FIELDS: [&str; 3] = ["category", "catalog_mode", "catalog_source"];

const EXPECTED_OPERATIONS: [(&str, &str, &str); 20] = [
    ("GET", "/api/v1/model-routing", "getModelRouting"),
    ("PUT", "/api/v1/model-routing", "putModelRouting"),
    ("GET", "/api/v1/providers", "listProviders"),
    ("POST", "/api/v1/providers", "createProvider"),
    (
        "GET",
        "/api/v1/providers/templates",
        "listProviderTemplates",
    ),
    (
        "POST",
        "/api/v1/providers/templates/compile",
        "compileProviderTemplate",
    ),
    ("POST", "/api/v1/providers/probe", "probeProvider"),
    (
        "GET",
        "/api/v1/providers/catpaw/local-import",
        "catpawLocalImportStatus",
    ),
    (
        "POST",
        "/api/v1/providers/catpaw/local-import",
        "catpawLocalImportApply",
    ),
    (
        "POST",
        "/api/v1/providers/catpaw/local-import/login",
        "catpawLocalImportLogin",
    ),
    ("GET", "/api/v1/providers/{provider_id}", "getProvider"),
    ("PATCH", "/api/v1/providers/{provider_id}", "updateProvider"),
    (
        "DELETE",
        "/api/v1/providers/{provider_id}",
        "deleteProvider",
    ),
    (
        "POST",
        "/api/v1/providers/{provider_id}/probe-cells/start",
        "startProviderProbeCells",
    ),
    (
        "GET",
        "/api/v1/providers/{provider_id}/probe-cells/status",
        "getProviderProbeCellsStatus",
    ),
    (
        "POST",
        "/api/v1/providers/{provider_id}/listed-models/import",
        "importListedProviderModels",
    ),
    (
        "PUT",
        "/api/v1/model-routing/credentials/{credential_id}/secret",
        "putCredentialSecret",
    ),
    (
        "POST",
        "/api/v1/model-routing/credentials/{credential_id}/secret/reveal",
        "revealCredentialSecret",
    ),
    (
        "POST",
        "/api/v1/model-routing/migration/plan",
        "planModelRoutingMigration",
    ),
    (
        "POST",
        "/api/v1/model-routing/migration/commit",
        "commitModelRoutingMigration",
    ),
];

pub struct LoadedContract {
    document: Value,
    schemas: Value,
    external_defs: Value,
    operations: Value,
}

impl LoadedContract {
    pub fn document(&self) -> &Value {
        &self.document
    }
}

fn load_entity_schema(text: &str) -> Result<Value, String> {
    let mut document: Value =
        serde_json::from_str(text).map_err(|error| format!("{ENTITY_SCHEMA}: {error}"))?;
    let root = document
        .as_object_mut()
        .ok_or_else(|| "model routing v2 entity schema must declare $defs".to_string())?;
    if !root.get("$defs").is_some_and(Value::is_object) {
        return Err("model routing v2 entity schema must declare $defs".into());
    }
    let properties = root
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| "model routing v2 entity schema must declare properties".to_string())?;
    let mut public_properties = Map::with_capacity(properties.len());
    for (name, spec) in properties {
        let is_private = spec
            .as_object()
            .and_then(|map| map.get("x-tofu-private"))
            .is_some_and(truthy);
        if !is_private {
            public_properties.insert(name.clone(), spec.clone());
        }
    }
    root.insert("properties".into(), Value::Object(public_properties));
    Ok(document)
}

fn inline_recipe_metadata(node: &Value, properties: &Object) -> Result<Value, String> {
    match node {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                if let Some(field_name) = reference.strip_prefix(RECIPE_PROPERTY_PREFIX) {
                    if !RECIPE_METADATA_FIELDS.contains(&field_name) {
                        return Err(format!(
                            "unsupported template metadata reference {reference:?}"
                        ));
                    }
                    let target = properties.get(field_name).ok_or_else(|| {
                        format!("unsupported template metadata reference {reference:?}")
                    })?;
                    return Ok(target.clone());
                }
            }
            let mut out = Map::with_capacity(map.len());
            for (key, value) in map {
                out.insert(key.clone(), inline_recipe_metadata(value, properties)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(inline_recipe_metadata(item, properties)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

fn rewrite_refs(node: &Value) -> Value {
    match node {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                if reference == EXTERNAL_DOCUMENT_REF {
                    return json!({"$ref": "#/$defs/__document"});
                }
                if let Some(name) = reference.strip_prefix(EXTERNAL_DEF_PREFIX) {
                    return json!({"$ref": format!("#/$defs/{name}")});
                }
            }
            let mut out = Map::with_capacity(map.len());
            for (key, child) in map {
                out.insert(key.clone(), rewrite_refs(child));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(rewrite_refs).collect()),
        other => other.clone(),
    }
}

fn referenced_local_schemas(node: &Value, found: &mut HashSet<String>) {
    match node {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                if let Some(name) = reference.strip_prefix(LOCAL_REF_PREFIX) {
                    found.insert(name.to_string());
                }
            }
            for child in map.values() {
                referenced_local_schemas(child, found);
            }
        }
        Value::Array(items) => {
            for child in items {
                referenced_local_schemas(child, found);
            }
        }
        _ => {}
    }
}

fn validate_external_refs(node: &Value, entity_defs: &Object, context: &str) -> Result<(), String> {
    match node {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                if reference == EXTERNAL_DOCUMENT_REF {
                    // valid document reference
                } else if let Some(name) = reference.strip_prefix(EXTERNAL_DEF_PREFIX) {
                    if !entity_defs.contains_key(name) {
                        return Err(format!("{context} references unknown entity $def {name:?}"));
                    }
                } else if !reference.starts_with(LOCAL_REF_PREFIX) {
                    return Err(format!("{context} has unsupported $ref {reference:?}"));
                }
            }
            for child in map.values() {
                validate_external_refs(child, entity_defs, context)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for child in items {
                validate_external_refs(child, entity_defs, context)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn response_ref(holder: &Value, context: &str) -> Result<String, String> {
    let holder_obj = holder
        .as_object()
        .ok_or_else(|| format!("{context} must be an object"))?;
    let schema = holder_obj
        .get("content")
        .and_then(Value::as_object)
        .and_then(|content| content.get("application/json"))
        .and_then(Value::as_object)
        .and_then(|media| media.get("schema"))
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{context} must declare an application/json schema"))?;
    let reference = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix(LOCAL_REF_PREFIX))
        .ok_or_else(|| format!("{context} must reference a named component schema"))?;
    Ok(reference.to_string())
}

pub fn load(
    contract_yaml: &str,
    entity_schema_json: &str,
    recipe_schema_json: &str,
) -> Result<LoadedContract, String> {
    let raw_document = load_yaml_unique(contract_yaml, CONTRACT)?;
    let raw_root = raw_document
        .as_object()
        .ok_or_else(|| "API v1 model-routing contract must be an object".to_string())?;
    if raw_root.get("openapi").and_then(Value::as_str) != Some("3.1.0") {
        return Err("API v1 model-routing contract must use OpenAPI 3.1.0".into());
    }
    if raw_root.get("x-tofu-contract").and_then(Value::as_str) != Some(CONTRACT_ID) {
        return Err("unexpected API v1 model-routing contract id".into());
    }
    if raw_root
        .get("x-tofu-routes-blueprint")
        .and_then(Value::as_str)
        != Some(ROUTES_BLUEPRINT)
    {
        return Err("unexpected x-tofu-routes-blueprint".into());
    }

    let recipe_doc: Value = serde_json::from_str(recipe_schema_json)
        .map_err(|error| format!("{RECIPE_SCHEMA}: {error}"))?;
    let recipe_properties = object(
        field(
            object(&recipe_doc, RECIPE_SCHEMA)?,
            "properties",
            RECIPE_SCHEMA,
        )?,
        "recipe properties",
    )?;
    let document = inline_recipe_metadata(&raw_document, recipe_properties)?;
    let root = object(&document, CONTRACT)?;

    let schemas = root
        .get("components")
        .and_then(Value::as_object)
        .and_then(|components| components.get("schemas"))
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
        .ok_or_else(|| "API v1 model-routing contract has no schemas".to_string())?;

    let paths = root
        .get("paths")
        .and_then(Value::as_object)
        .ok_or_else(|| "API v1 model-routing contract has no paths".to_string())?;

    let mut actual_operations: Vec<(String, String, String)> = Vec::new();
    let mut operation_specs = Map::new();

    for (path, path_item_value) in paths {
        if !path.starts_with("/api/v1/") {
            return Err(format!("contract path must be versioned v1: {path:?}"));
        }
        let path_item = path_item_value
            .as_object()
            .ok_or_else(|| format!("path item {path:?} must be an object"))?;
        let mut unknown: Vec<&str> = path_item
            .keys()
            .map(String::as_str)
            .filter(|method| !HTTP_METHODS.contains(method))
            .collect();
        if !unknown.is_empty() {
            unknown.sort_unstable();
            return Err(format!(
                "{path:?} declares unsupported methods: {}",
                unknown.join(", ")
            ));
        }
        for method in HTTP_METHODS {
            let Some(operation_value) = path_item.get(method) else {
                continue;
            };
            if operation_value.is_null() {
                continue;
            }
            let method_upper = method.to_ascii_uppercase();
            let operation = operation_value
                .as_object()
                .ok_or_else(|| format!("{method_upper} {path} must be an object"))?;
            let operation_id = operation
                .get("operationId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| format!("{method_upper} {path} has no operationId"))?;
            actual_operations.push((method_upper.clone(), path.clone(), operation_id.to_string()));

            let mut request_schema: Option<String> = None;
            if let Some(request_body) = operation.get("requestBody") {
                if !request_body.is_null() {
                    let required = request_body
                        .as_object()
                        .and_then(|body| body.get("required"))
                        .and_then(Value::as_bool)
                        == Some(true);
                    if !required {
                        return Err(format!(
                            "{method_upper} {path} requestBody must be required"
                        ));
                    }
                    let req =
                        response_ref(request_body, &format!("{method_upper} {path} request body"))?;
                    if !schemas.contains_key(&req) {
                        return Err(format!(
                            "{method_upper} {path} request schema {req:?} is not declared"
                        ));
                    }
                    request_schema = Some(req);
                }
            }

            let responses = operation
                .get("responses")
                .and_then(Value::as_object)
                .filter(|map| map.len() == 1)
                .ok_or_else(|| {
                    format!("{method_upper} {path} must declare exactly one success response")
                })?;
            let (status, response) = responses.iter().next().expect("len == 1");
            if status != "200" && status != "201" {
                return Err(format!(
                    "{method_upper} {path} success status must be 200 or 201"
                ));
            }
            let resp = response_ref(response, &format!("{method_upper} {path} response"))?;
            if !schemas.contains_key(&resp) {
                return Err(format!(
                    "{method_upper} {path} response schema {resp:?} is not declared"
                ));
            }
            let status_code: i64 = status
                .parse()
                .map_err(|error| format!("{method_upper} {path} status: {error}"))?;
            let mut spec = Map::new();
            spec.insert("method".into(), Value::String(method_upper));
            spec.insert("path".into(), Value::String(path.clone()));
            spec.insert(
                "request".into(),
                request_schema.map_or(Value::Null, Value::String),
            );
            spec.insert("response".into(), Value::String(resp));
            spec.insert("success".into(), json!(status_code));
            operation_specs.insert(operation_id.to_string(), Value::Object(spec));
        }
    }

    let mut expected: Vec<(String, String, String)> = EXPECTED_OPERATIONS
        .iter()
        .map(|(m, p, o)| ((*m).to_string(), (*p).to_string(), (*o).to_string()))
        .collect();
    expected.sort();
    actual_operations.sort();
    if actual_operations != expected {
        return Err("contract routes drifted from routes/api_v1/providers.py".into());
    }

    let entity_schema = load_entity_schema(entity_schema_json)?;
    let entity_defs = object(
        field(
            object(&entity_schema, ENTITY_SCHEMA)?,
            "$defs",
            ENTITY_SCHEMA,
        )?,
        "$defs",
    )?;
    for (name, schema) in schemas {
        validate_external_refs(schema, entity_defs, name)?;
    }

    let mut frontier: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for spec in operation_specs.values() {
        let spec_obj = object(spec, "operation spec")?;
        for key in ["request", "response"] {
            if let Some(schema_name) = spec_obj.get(key).and_then(Value::as_str) {
                if seen.insert(schema_name.to_string()) {
                    frontier.push(schema_name.to_string());
                }
            }
        }
    }
    while let Some(name) = frontier.pop() {
        let mut found = HashSet::new();
        referenced_local_schemas(&schemas[&name], &mut found);
        for child in found {
            if !schemas.contains_key(&child) {
                return Err(format!(
                    "schema {name:?} references undeclared schema {child:?}"
                ));
            }
            if seen.insert(child.clone()) {
                frontier.push(child);
            }
        }
    }
    let mut dead: Vec<&str> = schemas
        .keys()
        .map(String::as_str)
        .filter(|name| !seen.contains(*name))
        .collect();
    if !dead.is_empty() {
        dead.sort_unstable();
        return Err(format!(
            "unreferenced component schemas: {}",
            dead.join(", ")
        ));
    }

    let rewritten_schemas = rewrite_refs(&Value::Object(schemas.clone()));
    let mut external_defs = entity_defs.clone();
    external_defs.insert("__document".into(), entity_schema);

    Ok(LoadedContract {
        document,
        schemas: rewritten_schemas,
        external_defs: Value::Object(external_defs),
        operations: Value::Object(operation_specs),
    })
}

pub fn render_python(loaded: &LoadedContract) -> String {
    let lines = [
        "\"\"\"AUTO-GENERATED by scripts/gen_api_v1_model_routing_contract.py.".to_string(),
        String::new(),
        "Canonical sources: contracts/api_v1_model_routing.yaml and".to_string(),
        "contracts/model_routing_v2.schema.json and provider_offering_recipe_v1.schema.json."
            .to_string(),
        "DO NOT EDIT BY HAND.".to_string(),
        "\"\"\"".to_string(),
        String::new(),
        "from __future__ import annotations".to_string(),
        String::new(),
        "from collections.abc import Mapping".to_string(),
        "import math".to_string(),
        "import re".to_string(),
        "from typing import Any".to_string(),
        String::new(),
        format!("CONTRACT_ID = {}", python_string(CONTRACT_ID)),
        format!("ROUTES_BLUEPRINT = {}", python_string(ROUTES_BLUEPRINT)),
        format!(
            "OPENAPI_SCHEMAS = {}",
            python_pformat(&loaded.schemas, 100, true)
        ),
        format!(
            "EXTERNAL_DEFS = {}",
            python_pformat(&loaded.external_defs, 100, true)
        ),
        format!(
            "OPERATIONS = {}",
            python_pformat(&loaded.operations, 100, true)
        ),
        String::new(),
        PYTHON_RUNTIME.to_string(),
        String::new(),
    ];
    lines.join("\n")
}

fn pascal_case(name: &str) -> String {
    let mut out = String::new();
    for part in name.split(['_', '-']) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.extend(chars);
        }
    }
    out
}

fn ts_ref_name(reference: &str) -> Result<String, String> {
    if let Some(name) = reference.strip_prefix(LOCAL_REF_PREFIX) {
        return Ok(name.to_string());
    }
    if let Some(name) = reference.strip_prefix("#/$defs/") {
        if name == "__document" {
            return Ok("ModelRoutingDocument".into());
        }
        return Ok(format!("ModelRouting{}", pascal_case(name)));
    }
    Err(format!("unsupported contract reference {reference:?}"))
}

fn typescript_type(schema_value: &Value) -> Result<String, String> {
    let Some(schema) = schema_value.as_object() else {
        return Ok("unknown".into());
    };
    if schema.is_empty() {
        return Ok("unknown".into());
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        return ts_ref_name(reference);
    }
    if let Some(constant) = schema.get("const") {
        return python_json_compact(constant);
    }
    if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
        if !choices.is_empty() {
            let parts: Vec<String> = choices
                .iter()
                .map(python_json_compact)
                .collect::<Result<_, _>>()?;
            return Ok(parts.join(" | "));
        }
    }
    let variants = schema
        .get("oneOf")
        .filter(|v| truthy(v))
        .or_else(|| schema.get("anyOf"));
    if let Some(items) = variants.and_then(Value::as_array) {
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(format!("({})", typescript_type(item)?));
        }
        return Ok(parts.join(" | "));
    }
    if let Some(kind) = schema.get("type") {
        if let Some(kinds) = kind.as_array() {
            let mut parts = Vec::with_capacity(kinds.len());
            for variant in kinds {
                let mut cloned = schema.clone();
                cloned.insert("type".into(), variant.clone());
                parts.push(typescript_type(&Value::Object(cloned))?);
            }
            return Ok(parts.join(" | "));
        }
        if let Some(kind_str) = kind.as_str() {
            match kind_str {
                "string" => return Ok("string".into()),
                "integer" | "number" => return Ok("number".into()),
                "boolean" => return Ok("boolean".into()),
                "null" => return Ok("null".into()),
                "array" => {
                    let empty = Value::Object(Map::new());
                    let items = schema.get("items").unwrap_or(&empty);
                    return Ok(format!("ReadonlyArray<{}>", typescript_type(items)?));
                }
                _ => {}
            }
        }
    }
    if schema.get("type").and_then(Value::as_str) == Some("object")
        || schema.contains_key("properties")
    {
        let empty_props = Map::new();
        let properties = schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty_props);
        let required: HashSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut members: Vec<String> = Vec::new();
        for (name, child) in properties {
            let optional = if required.contains(name.as_str()) {
                ""
            } else {
                "?"
            };
            let quoted_name = serde_json::to_string(name)
                .map_err(|error| format!("ts property name: {error}"))?;
            members.push(format!(
                "  {quoted_name}{optional}: {};",
                typescript_type(child)?
            ));
        }
        match schema.get("additionalProperties") {
            Some(Value::Bool(true)) => members.push("  [key: string]: unknown;".into()),
            Some(additional @ Value::Object(_)) => {
                members.push(format!(
                    "  [key: string]: {};",
                    typescript_type(additional)?
                ));
            }
            _ => {}
        }
        return Ok(format!("{{\n{}\n}}", members.join("\n")));
    }
    Ok("unknown".into())
}

pub fn render_typescript(loaded: &LoadedContract) -> Result<String, String> {
    let external_defs = object(&loaded.external_defs, "external defs")?;
    let schemas = object(&loaded.schemas, "schemas")?;
    let contract_id_json =
        serde_json::to_string(CONTRACT_ID).map_err(|error| format!("contract id json: {error}"))?;
    let mut lines = vec![
        "/* AUTO-GENERATED by scripts/gen_api_v1_model_routing_contract.py.".to_string(),
        " * Canonical sources: contracts/api_v1_model_routing.yaml and".to_string(),
        " * contracts/model_routing_v2.schema.json and provider_offering_recipe_v1.schema.json."
            .to_string(),
        " * DO NOT EDIT BY HAND.".to_string(),
        " *".to_string(),
        " * Type-level mirror only; the server-side generated module is the".to_string(),
        " * runtime validation authority. Conditional keywords (allOf/if/then/".to_string(),
        " * else/not) and uniqueness bounds are enforced there, not here.".to_string(),
        " */".to_string(),
        String::new(),
        format!("export const API_V1_MODEL_ROUTING_CONTRACT_ID = {contract_id_json} as const;"),
        String::new(),
    ];
    for (name, schema) in external_defs {
        if name == "__document" {
            lines.push(format!(
                "export type ModelRoutingDocument = {};",
                typescript_type(schema)?
            ));
        } else {
            lines.push(format!(
                "export type ModelRouting{} = {};",
                pascal_case(name),
                typescript_type(schema)?
            ));
        }
        lines.push(String::new());
    }
    let document_alias = json!({"$ref": "#/$defs/__document"});
    for (name, schema) in schemas {
        if schema == &document_alias {
            continue;
        }
        lines.push(format!(
            "export type {name} = {};",
            typescript_type(schema)?
        ));
        lines.push(String::new());
    }
    Ok(lines.join("\n"))
}

pub fn render_inference_defaults(defaults_json: &str) -> Result<String, String> {
    let defaults: Value = serde_json::from_str(defaults_json)
        .map_err(|error| format!("{INFERENCE_DEFAULTS_SOURCE}: {error}"))?;
    let root = object(&defaults, INFERENCE_DEFAULTS_SOURCE)?;
    let _ = string(
        field(root, "contract_version", INFERENCE_DEFAULTS_SOURCE)?,
        "contract_version",
    )?;
    if !field(root, "groups", INFERENCE_DEFAULTS_SOURCE)?.is_array() {
        return Err(format!(
            "{INFERENCE_DEFAULTS_SOURCE}: groups must be an array"
        ));
    }
    let payload = python_json_pretty_sorted(&defaults)?;
    let mut lines = vec![
        "\"\"\"AUTO-GENERATED by scripts/gen_api_v1_model_routing_contract.py.".to_string(),
        String::new(),
        "Source: lib/model_info/model_inference_defaults.json.".to_string(),
        "Import with the running schema/compiler revision; do not read the source JSON at runtime."
            .to_string(),
        "DO NOT EDIT BY HAND.".to_string(),
        "\"\"\"".to_string(),
        String::new(),
        "DEFAULTS_JSON = (".to_string(),
    ];
    for line in splitlines_keepends(&payload) {
        lines.push(format!("    {}", python_string(line)));
    }
    lines.push(")".to_string());
    lines.push(String::new());
    Ok(lines.join("\n"))
}

const PYTHON_RUNTIME: &str = r##"class ContractViolation(ValueError):
    def __init__(self, schema_name: str, violations: list[str]):
        self.schema_name = schema_name
        self.violations = tuple(violations)
        super().__init__(
            f"{schema_name} contract violation: " + "; ".join(violations[:3])
        )


def _json_values_equal(left: Any, right: Any) -> bool:
    if left is right or left == right:
        if isinstance(left, bool) != isinstance(right, bool):
            return False
        return type(left) is type(right) or not isinstance(
            left, (int, float),
        )
    return False


def _resolve_ref(ref: str) -> Mapping[str, Any] | None:
    local_prefix = "#/components/schemas/"
    defs_prefix = "#/$defs/"
    if ref.startswith(local_prefix):
        return OPENAPI_SCHEMAS.get(ref[len(local_prefix):])
    if ref.startswith(defs_prefix):
        return EXTERNAL_DEFS.get(ref[len(defs_prefix):])
    return None


def _validate(schema_value: Any, value: Any, path: str) -> list[str]:
    schema = schema_value if isinstance(schema_value, Mapping) else {}
    ref = schema.get("$ref")
    if isinstance(ref, str):
        target = _resolve_ref(ref)
        return (
            _validate(target, value, path)
            if target is not None
            else [f"{path}: unknown schema reference"]
        )
    errors: list[str] = []
    variants = schema.get("oneOf")
    if isinstance(variants, list):
        matches = sum(not _validate(item, value, path) for item in variants)
        if matches != 1:
            errors.append(f"{path}: expected exactly one variant")
    variants = schema.get("anyOf")
    if isinstance(variants, list) and not any(
        not _validate(item, value, path) for item in variants
    ):
        errors.append(f"{path}: expected a declared variant")
    conjunction = schema.get("allOf")
    if isinstance(conjunction, list):
        for item in conjunction:
            errors.extend(_validate(item, value, path))
    condition = schema.get("if")
    if isinstance(condition, Mapping):
        branch = schema.get("then") if not _validate(condition, value, path) \
            else schema.get("else")
        if isinstance(branch, Mapping):
            errors.extend(_validate(branch, value, path))
    negation = schema.get("not")
    if isinstance(negation, Mapping) and not _validate(negation, value, path):
        errors.append(f"{path}: value matches a forbidden shape")
    if errors:
        return errors
    if "const" in schema and not _json_values_equal(value, schema["const"]):
        return [f"{path}: unexpected constant value"]
    choices = schema.get("enum")
    if isinstance(choices, list) and not any(
        _json_values_equal(value, choice) for choice in choices
    ):
        return [f"{path}: value is outside the declared vocabulary"]
    kind = schema.get("type")
    if isinstance(kind, list):
        return [] if any(
            not _validate(dict(schema, type=variant), value, path)
            for variant in kind
        ) else [f"{path}: expected a declared type"]
    if kind == "null":
        return [] if value is None else [f"{path}: expected null"]
    if kind == "string":
        if not isinstance(value, str):
            return [f"{path}: expected string"]
        if isinstance(schema.get("minLength"), int) \
                and len(value) < schema["minLength"]:
            return [f"{path}: string is too short"]
        if isinstance(schema.get("maxLength"), int) \
                and len(value) > schema["maxLength"]:
            return [f"{path}: string is too long"]
        pattern = schema.get("pattern")
        if isinstance(pattern, str):
            try:
                matches = re.search(pattern, value)
            except re.error:
                return [f"{path}: contract has an invalid string pattern"]
            if matches is None:
                return [f"{path}: string does not match the declared pattern"]
        return []
    if kind in {"integer", "number"}:
        if (not isinstance(value, (int, float)) or isinstance(value, bool)
                or (kind == "integer" and not isinstance(value, int))):
            return [f"{path}: expected {kind}"]
        if isinstance(value, float) and not math.isfinite(value):
            return [f"{path}: number must be finite"]
        if isinstance(schema.get("minimum"), (int, float)) \
                and not isinstance(schema["minimum"], bool) \
                and value < schema["minimum"]:
            return [f"{path}: number is below minimum"]
        if isinstance(schema.get("maximum"), (int, float)) \
                and not isinstance(schema["maximum"], bool) \
                and value > schema["maximum"]:
            return [f"{path}: number is above maximum"]
        return []
    if kind == "boolean":
        return [] if isinstance(value, bool) else [f"{path}: expected boolean"]
    if kind == "array":
        if not isinstance(value, list):
            return [f"{path}: expected array"]
        if isinstance(schema.get("maxItems"), int) \
                and len(value) > schema["maxItems"]:
            return [f"{path}: array is too large"]
        if schema.get("uniqueItems") is True:
            for index, item in enumerate(value):
                if any(
                    _json_values_equal(item, other)
                    for other in value[index + 1:]
                ):
                    return [f"{path}: array items are not unique"]
        errors = []
        for index, item in enumerate(value):
            errors.extend(
                _validate(schema.get("items", {}), item, f"{path}[{index}]")
            )
        return errors
    if kind == "object" or any(
        keyword in schema
        for keyword in (
            "properties",
            "required",
            "minProperties",
            "maxProperties",
            "propertyNames",
            "additionalProperties",
        )
    ):
        if not isinstance(value, Mapping):
            # Applicator keywords ignore non-object instances unless the
            # schema explicitly requires an object.
            return [] if kind != "object" else [f"{path}: expected object"]
        properties = schema.get("properties")
        properties = properties if isinstance(properties, Mapping) else {}
        errors = []
        if isinstance(schema.get("minProperties"), int) \
                and len(value) < schema["minProperties"]:
            errors.append(f"{path}: object has too few properties")
        if isinstance(schema.get("maxProperties"), int) \
                and len(value) > schema["maxProperties"]:
            errors.append(f"{path}: object has too many properties")
        property_names = schema.get("propertyNames")
        if isinstance(property_names, Mapping):
            for field in value:
                errors.extend(
                    _validate(property_names, field, f"{path}.{field}")
                )
        for field in schema.get("required") or []:
            if isinstance(field, str) and field not in value:
                errors.append(f"{path}.{field}: required")
        for field, child in properties.items():
            if field in value:
                errors.extend(_validate(child, value[field], f"{path}.{field}"))
        if schema.get("additionalProperties") is False:
            errors.extend(
                f"{path}.{field}: undeclared field"
                for field in value
                if field not in properties
            )
        elif isinstance(schema.get("additionalProperties"), Mapping):
            additional_schema = schema["additionalProperties"]
            for field, child_value in value.items():
                if field not in properties:
                    errors.extend(
                        _validate(
                            additional_schema, child_value, f"{path}.{field}",
                        )
                    )
        return errors
    return []


def violations(schema_name: str, value: Any) -> list[str]:
    schema = OPENAPI_SCHEMAS.get(schema_name)
    if schema is None:
        return ["schema is not registered"]
    return _validate(schema, value, "$")


def decode(schema_name: str, value: Any) -> Any:
    found = violations(schema_name, value)
    if found:
        raise ContractViolation(schema_name, found)
    return value


def decode_request(operation_id: str, value: Any) -> Any:
    spec = OPERATIONS.get(operation_id)
    if spec is None or spec["request"] is None:
        raise ContractViolation(operation_id, ["operation has no request schema"])
    return decode(spec["request"], value)


def decode_response(operation_id: str, value: Any) -> Any:
    spec = OPERATIONS.get(operation_id)
    if spec is None:
        raise ContractViolation(operation_id, ["operation is not registered"])
    return decode(spec["response"], value)


__all__ = [
    "CONTRACT_ID",
    "EXTERNAL_DEFS",
    "OPENAPI_SCHEMAS",
    "OPERATIONS",
    "ROUTES_BLUEPRINT",
    "ContractViolation",
    "decode",
    "decode_request",
    "decode_response",
    "violations",
]"##;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    fn repo_root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("packages/tofu-xtask sits two levels below repository root")
    }

    #[test]
    fn committed_outputs_match_byte_for_byte() {
        let root = repo_root();
        let contract_yaml = fs::read_to_string(root.join(CONTRACT)).expect("read contract");
        let entity_json = fs::read_to_string(root.join(ENTITY_SCHEMA)).expect("read entity");
        let recipe_json = fs::read_to_string(root.join(RECIPE_SCHEMA)).expect("read recipe");
        let defaults_json =
            fs::read_to_string(root.join(INFERENCE_DEFAULTS_SOURCE)).expect("read defaults");

        let loaded = load(&contract_yaml, &entity_json, &recipe_json).expect("load contract");

        let cases = [
            (PYTHON_OUTPUT, render_python(&loaded)),
            (TYPESCRIPT_OUTPUT, render_typescript(&loaded).unwrap()),
            (
                INFERENCE_DEFAULTS_OUTPUT,
                render_inference_defaults(&defaults_json).unwrap(),
            ),
        ];
        for (path, rendered) in cases {
            let committed = fs::read_to_string(root.join(path))
                .unwrap_or_else(|error| panic!("read {path}: {error}"));
            assert_eq!(rendered, committed, "byte mismatch in {path}");
        }
    }

    #[test]
    fn rejects_unreferenced_schema_and_duplicate_keys() {
        let root = repo_root();
        let contract_yaml = fs::read_to_string(root.join(CONTRACT)).expect("read contract");
        let entity_json = fs::read_to_string(root.join(ENTITY_SCHEMA)).expect("read entity");
        let recipe_json = fs::read_to_string(root.join(RECIPE_SCHEMA)).expect("read recipe");

        let with_dead = format!("{contract_yaml}\n    OrphanSchema:\n      type: object\n");
        let err = load(&with_dead, &entity_json, &recipe_json).err().unwrap();
        assert!(err.contains("unreferenced component schemas"), "{err}");

        let dup = format!("{contract_yaml}\nopenapi: 3.1.0\n");
        assert!(load(&dup, &entity_json, &recipe_json).is_err());
    }
}
