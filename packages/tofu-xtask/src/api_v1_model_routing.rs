//! `contracts/api_v1_model_routing.yaml` + `contracts/model_routing_v2.schema.json`
//! + `contracts/provider_offering_recipe_v1.schema.json`
//!
//! Renders the browser TypeScript mirror:
//!
//! - `frontend/src/api/api-v1-model-routing.generated.ts`

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::json::{field, object, truthy, Object};
use crate::yaml_json::{load_yaml_unique, python_json_compact};

pub const CONTRACT: &str = "contracts/api_v1_model_routing.yaml";
pub const ENTITY_SCHEMA: &str = "contracts/model_routing_v2.schema.json";
pub const RECIPE_SCHEMA: &str = "contracts/provider_offering_recipe_v1.schema.json";

pub const TYPESCRIPT_OUTPUT: &str = "frontend/src/api/api-v1-model-routing.generated.ts";

pub const CONTRACT_ID: &str = "tofu.api-v1-model-routing/v1";
const ROUTES_BLUEPRINT: &str = "routes.api_v1.providers:api_v1_providers_bp";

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
    schemas: Value,
    external_defs: Value,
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
        return Err("contract routes drifted from expected model-routing operations".into());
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

    let _ = operation_specs;
    Ok(LoadedContract {
        schemas: rewritten_schemas,
        external_defs: Value::Object(external_defs),
    })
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
        "/* AUTO-GENERATED by tofu-xtask contracts (packages/tofu-xtask).".to_string(),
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

        let loaded = load(&contract_yaml, &entity_json, &recipe_json).expect("load contract");

        let rendered = render_typescript(&loaded).unwrap();
        let committed = fs::read_to_string(root.join(TYPESCRIPT_OUTPUT))
            .unwrap_or_else(|error| panic!("read {TYPESCRIPT_OUTPUT}: {error}"));
        assert_eq!(rendered, committed, "byte mismatch in {TYPESCRIPT_OUTPUT}");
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
        let dup_err = load(&dup, &entity_json, &recipe_json)
            .err()
            .expect("duplicate top-level key must be rejected");
        assert!(
            dup_err.contains("duplicate entry with key \"openapi\""),
            "unexpected duplicate-key error: {dup_err}"
        );
    }
}
