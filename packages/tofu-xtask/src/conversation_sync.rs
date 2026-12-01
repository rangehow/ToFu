//! `contracts/conversation_sync_v3.yaml` + `contracts/api_v4.yaml` (major version)
//! -> Python contract mirror, TypeScript client/validator, and Tofu-DB Rust vocabulary/bounds:
//!
//! - `lib/conversation_sync/generated_contract.py`
//! - `packages/tofu-db/src/generated_system_note_vocabulary.rs`
//! - `packages/tofu-db/src/generated_conversation_change_page.rs`
//! - `frontend/src/api/conversation-sync.generated.ts`

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::json::{array, field, object, string, truthy, Object};
use crate::python::{
    load_yaml_unique, python_json_compact, python_json_pretty_sorted, python_pformat, python_string,
};

pub const CONTRACT: &str = "contracts/conversation_sync_v3.yaml";
pub const API_RELEASE_CONTRACT: &str = "contracts/api_v4.yaml";
pub const PYTHON_OUTPUT: &str = "lib/conversation_sync/generated_contract.py";
pub const RUST_NOTE_VOCABULARY_OUTPUT: &str =
    "packages/tofu-db/src/generated_system_note_vocabulary.rs";
pub const RUST_CHANGE_PAGE_OUTPUT: &str =
    "packages/tofu-db/src/generated_conversation_change_page.rs";
pub const TYPESCRIPT_OUTPUT: &str = "frontend/src/api/conversation-sync.generated.ts";

const HTTP_METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];
const BROWSER_STREAM_FIXED_QUERY: [(&str, &str); 2] = [
    ("diagnosticPayload", "none"),
    ("providerReplayPayload", "none"),
];

pub struct LoadedContract {
    document: Value,
    api_major: i64,
}

impl LoadedContract {
    pub fn document(&self) -> &Value {
        &self.document
    }
}

struct ClientOperation {
    client_name: String,
    client_kind: String,
    path: String,
    method: String,
    path_names: Vec<String>,
    query_names: Vec<String>,
    fixed_query: Vec<(String, String)>,
    request_schema: Option<String>,
    request_body_present: bool,
    response_schema: Option<String>,
    event_stream: bool,
    idempotent_retry: bool,
    timeout_ms: Option<Value>,
}

fn exact_keys(map: &Object, expected: &[&str]) -> bool {
    if map.len() != expected.len() {
        return false;
    }
    let actual: HashSet<&str> = map.keys().map(String::as_str).collect();
    expected.iter().all(|key| actual.contains(key))
}

fn is_ts_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Extract `{param}` names matching Python `re.findall(r'\{([A-Za-z][A-Za-z0-9_]*)\}', path)`.
fn extract_path_placeholders(path: &str) -> Vec<String> {
    let bytes = path.as_bytes();
    let mut names = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'{' {
            let start = index + 1;
            if start < bytes.len() && bytes[start].is_ascii_alphabetic() {
                let mut end = start + 1;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == b'}' {
                    names.push(path[start..end].to_string());
                    index = end + 1;
                    continue;
                }
            }
        }
        index += 1;
    }
    names
}

/// Exact mirror of Python `urllib.parse.quote_plus(text)` for UTF-8 strings.
fn quote_plus(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            other => {
                out.push_str(&format!("%{other:02X}"));
            }
        }
    }
    out
}

fn urlencode(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", quote_plus(key), quote_plus(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_api_major(api_release_yaml: &str) -> Result<i64, String> {
    let release = load_yaml_unique(api_release_yaml, API_RELEASE_CONTRACT)?;
    let root = object(&release, API_RELEASE_CONTRACT)?;
    match root.get("x-tofu-api-major").and_then(Value::as_i64) {
        Some(major) if major > 0 => Ok(major),
        _ => Err("API release contract has an invalid HTTP major".into()),
    }
}

fn schema_ref_name(schema: Option<&Value>, context: &str) -> Result<String, String> {
    let map = schema
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{context} must be a schema object"))?;
    let prefix = "#/components/schemas/";
    let reference = map
        .get("$ref")
        .and_then(Value::as_str)
        .filter(|value| value.starts_with(prefix))
        .ok_or_else(|| format!("{context} must reference a named component schema"))?;
    Ok(reference[prefix.len()..].to_string())
}

fn resolve_parameter<'a>(document: &'a Object, value: &'a Value) -> Result<&'a Object, String> {
    let map = value
        .as_object()
        .ok_or_else(|| "operation parameter must be an object".to_string())?;
    let Some(ref_val) = map.get("$ref") else {
        return Ok(map);
    };
    if !truthy(ref_val) {
        return Ok(map);
    }
    let prefix = "#/components/parameters/";
    let reference = ref_val
        .as_str()
        .filter(|text| text.starts_with(prefix))
        .ok_or_else(|| format!("unsupported parameter reference {ref_val:?}"))?;
    let name = &reference[prefix.len()..];
    document
        .get("components")
        .and_then(Value::as_object)
        .and_then(|components| components.get("parameters"))
        .and_then(Value::as_object)
        .and_then(|parameters| parameters.get(name))
        .and_then(Value::as_object)
        .ok_or_else(|| format!("unknown parameter reference {reference:?}"))
}

fn command_retry_policy(document: &Object) -> Result<&Object, String> {
    let required = [
        "maxAttempts",
        "baseDelayMs",
        "minDelayMs",
        "maxDelayMs",
        "jitterRatio",
        "httpStatuses",
        "storageCodes",
        "transportCodes",
    ];
    let policy = document
        .get("x-tofu-command-retry")
        .and_then(Value::as_object)
        .filter(|map| exact_keys(map, &required))
        .ok_or_else(|| {
            let mut sorted = required;
            sorted.sort_unstable();
            format!(
                "x-tofu-command-retry must declare exactly: {}",
                sorted.join(", ")
            )
        })?;

    let mut ints = HashMap::new();
    for name in ["maxAttempts", "baseDelayMs", "minDelayMs", "maxDelayMs"] {
        let value = policy
            .get(name)
            .and_then(Value::as_i64)
            .filter(|number| *number >= 0)
            .ok_or_else(|| format!("x-tofu-command-retry.{name} must be a non-negative integer"))?;
        ints.insert(name, value);
    }
    let max_attempts = ints["maxAttempts"];
    if !(2..=10).contains(&max_attempts) {
        return Err("x-tofu-command-retry.maxAttempts must be between 2 and 10".into());
    }
    if !(ints["minDelayMs"] <= ints["baseDelayMs"] && ints["baseDelayMs"] <= ints["maxDelayMs"]) {
        return Err("x-tofu-command-retry delay bounds are inconsistent".into());
    }
    let jitter = policy
        .get("jitterRatio")
        .and_then(Value::as_f64)
        .filter(|value| (0.0..=1.0).contains(value))
        .ok_or_else(|| "x-tofu-command-retry.jitterRatio must be between 0 and 1".to_string())?;
    let _ = jitter;

    let statuses = policy
        .get("httpStatuses")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| "x-tofu-command-retry.httpStatuses is invalid".to_string())?;
    let mut seen_statuses = HashSet::new();
    for item in statuses {
        let code = item
            .as_i64()
            .filter(|code| (400..=599).contains(code))
            .ok_or_else(|| "x-tofu-command-retry.httpStatuses is invalid".to_string())?;
        if !seen_statuses.insert(code) {
            return Err("x-tofu-command-retry.httpStatuses is invalid".into());
        }
    }

    for name in ["storageCodes", "transportCodes"] {
        let values = policy
            .get(name)
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
            .ok_or_else(|| format!("x-tofu-command-retry.{name} is invalid"))?;
        let mut seen = HashSet::new();
        for item in values {
            let text = item
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("x-tofu-command-retry.{name} is invalid"))?;
            if !seen.insert(text) {
                return Err(format!("x-tofu-command-retry.{name} is invalid"));
            }
        }
    }
    Ok(policy)
}

fn validate_turn_document_owners(schemas: &Object) -> Result<(), String> {
    let expected_references = [
        ("TurnRecord", "projection", "TurnProjection"),
        ("TurnRecord", "settlement", "TurnSettlement"),
        ("TurnRuntimeStateChange", "settlement", "TurnSettlement"),
        ("UpdateTurnRequest", "projection", "TurnProjection"),
    ];
    for (schema_name, property_name, expected_name) in expected_references {
        let child = schemas
            .get(schema_name)
            .and_then(Value::as_object)
            .and_then(|schema| schema.get("properties"))
            .and_then(Value::as_object)
            .and_then(|props| props.get(property_name));
        let actual_name = schema_ref_name(child, &format!("{schema_name}.{property_name}"))?;
        if actual_name != expected_name {
            return Err(format!(
                "{schema_name}.{property_name} must reference {expected_name}"
            ));
        }
    }
    let payload_props = schemas
        .get("AttemptEvent")
        .and_then(Value::as_object)
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
        .and_then(|props| props.get("payload"))
        .and_then(Value::as_object)
        .and_then(|payload| payload.get("properties"))
        .and_then(Value::as_object);
    for (property_name, expected_name) in [
        ("projection", "TurnProjection"),
        ("settlement", "TurnSettlement"),
    ] {
        let child = payload_props.and_then(|props| props.get(property_name));
        let actual_name = schema_ref_name(child, &format!("AttemptEvent.payload.{property_name}"))?;
        if actual_name != expected_name {
            return Err(format!(
                "AttemptEvent.payload.{property_name} must reference {expected_name}"
            ));
        }
    }
    Ok(())
}

fn validate_cursor_lineage(document: &Object, schemas: &Object) -> Result<(), String> {
    let lineage = document
        .get("x-tofu-stream")
        .and_then(Value::as_object)
        .and_then(|stream| stream.get("cursorLineage"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            "x-tofu-stream.cursorLineage must name authorityEpoch, syncSeq and changeDigest"
                .to_string()
        })?;
    let names_ok = lineage
        .get("names")
        .and_then(Value::as_array)
        .map(|items| {
            items.iter().map(|item| item.as_str()).collect::<Vec<_>>()
                == vec![
                    Some("authorityEpoch"),
                    Some("syncSeq"),
                    Some("changeDigest"),
                ]
        })
        .unwrap_or(false);
    if !names_ok {
        return Err(
            "x-tofu-stream.cursorLineage must name authorityEpoch, syncSeq and changeDigest".into(),
        );
    }
    let reasons: HashSet<&str> = schemas
        .get("SyncResetRequired")
        .and_then(Value::as_object)
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("reason"))
        .and_then(Value::as_object)
        .and_then(|r| r.get("enum"))
        .and_then(Value::as_array)
        .ok_or_else(|| "SyncResetRequired.properties.reason.enum missing".to_string())?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let resets = lineage
        .get("resetReasons")
        .and_then(Value::as_object)
        .filter(|map| exact_keys(map, &["changeReplaced", "lineageUnproven", "withoutLineage"]))
        .ok_or_else(|| {
            "x-tofu-stream.cursorLineage.resetReasons must map changeReplaced, lineageUnproven and withoutLineage to SyncResetRequired reasons"
                .to_string()
        })?;
    for val in resets.values() {
        if val.as_str().is_none_or(|reason| !reasons.contains(reason)) {
            return Err(
                "x-tofu-stream.cursorLineage.resetReasons must map changeReplaced, lineageUnproven and withoutLineage to SyncResetRequired reasons"
                    .into(),
            );
        }
    }
    Ok(())
}

fn client_operations(document: &Object, api_major: i64) -> Result<Vec<ClientOperation>, String> {
    let mut operations = Vec::new();
    let mut client_names = HashSet::new();
    let mut operation_ids = HashSet::new();
    let paths = document
        .get("paths")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
        .ok_or_else(|| "conversation sync contract has no paths".to_string())?;
    if api_major <= 0 {
        return Err("API release contract has an invalid HTTP major".into());
    }
    let http_prefix = format!("/api/v{api_major}/");

    for (path, path_item_val) in paths {
        if !path.starts_with(&http_prefix) {
            return Err(format!(
                "conversation sync path must use {http_prefix}: {path:?}"
            ));
        }
        let path_item = path_item_val
            .as_object()
            .ok_or_else(|| format!("path item {path:?} must be an object"))?;
        for method in HTTP_METHODS {
            let Some(op_val) = path_item.get(method) else {
                continue;
            };
            if op_val.is_null() {
                continue;
            }
            let method_upper = method.to_ascii_uppercase();
            let operation = op_val
                .as_object()
                .ok_or_else(|| format!("{method_upper} {path} must be an object"))?;
            let client_name = operation
                .get("x-tofu-client")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("{method_upper} {path} has no x-tofu-client"))?;
            if !client_names.insert(client_name.to_string()) {
                return Err(format!("duplicate x-tofu-client {client_name:?}"));
            }
            let client_kind = match operation.get("x-tofu-client-kind") {
                None => "json",
                Some(Value::String(text)) => text.as_str(),
                Some(_) => {
                    return Err(format!(
                        "{method_upper} {path} has invalid x-tofu-client-kind"
                    ));
                }
            };
            if client_kind != "json" && client_kind != "url" {
                return Err(format!(
                    "{method_upper} {path} has invalid x-tofu-client-kind"
                ));
            }
            let operation_id = operation
                .get("operationId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("{method_upper} {path} has no operationId"))?;
            if !operation_ids.insert(operation_id.to_string()) {
                return Err(format!("duplicate operationId {operation_id:?}"));
            }

            let raw_params = match operation.get("parameters") {
                None => &[][..],
                Some(val) => array(val, &format!("{method_upper} {path} parameters"))?.as_slice(),
            };
            let mut parameters = Vec::with_capacity(raw_params.len());
            for raw_param in raw_params {
                parameters.push(resolve_parameter(document, raw_param)?);
            }
            let path_names = extract_path_placeholders(path);
            let declared_path_names: HashSet<String> = parameters
                .iter()
                .filter(|param| param.get("in").and_then(Value::as_str) == Some("path"))
                .map(|param| value_to_py_str(param.get("name")))
                .collect();
            let path_name_set: HashSet<String> = path_names.iter().cloned().collect();
            if path_name_set != declared_path_names {
                return Err(format!(
                    "{method_upper} {path} path parameters do not match placeholders"
                ));
            }

            let mut query_names = Vec::new();
            let mut query_parameters: HashMap<String, &Object> = HashMap::new();
            for param in &parameters {
                if param.get("in").and_then(Value::as_str) == Some("query") {
                    let name = value_to_py_str(param.get("name"));
                    query_names.push(name.clone());
                    query_parameters.insert(name, *param);
                }
            }

            let mut fixed_query = Vec::new();
            if let Some(raw_fq_val) = operation.get("x-tofu-client-fixed-query") {
                let raw_fq = raw_fq_val.as_object().ok_or_else(|| {
                    format!("{method_upper} {path} x-tofu-client-fixed-query must be an object")
                })?;
                for (name, raw_value) in raw_fq {
                    let Some(param) = query_parameters.get(name) else {
                        return Err(format!(
                            "{method_upper} {path} fixes undeclared query {name:?}"
                        ));
                    };
                    let val_str = raw_value.as_str().ok_or_else(|| {
                        format!("{method_upper} {path} fixed query {name:?} must be a string")
                    })?;
                    let enum_values = param
                        .get("schema")
                        .and_then(Value::as_object)
                        .and_then(|schema| schema.get("enum"))
                        .and_then(Value::as_array);
                    let in_enum = enum_values
                        .map(|items| items.iter().any(|item| item.as_str() == Some(val_str)))
                        .unwrap_or(false);
                    if !in_enum {
                        return Err(format!(
                            "{method_upper} {path} fixed query {name:?} must select a declared enum value"
                        ));
                    }
                    fixed_query.push((name.clone(), val_str.to_string()));
                }
            }

            let request_body = operation.get("requestBody").and_then(Value::as_object);
            let request_body_present = request_body.is_some();
            let request_schema = if let Some(rb) = request_body {
                if rb.get("required").is_some_and(truthy) {
                    let schema = rb
                        .get("content")
                        .and_then(Value::as_object)
                        .and_then(|c| c.get("application/json"))
                        .and_then(Value::as_object)
                        .and_then(|json| json.get("schema"));
                    Some(schema_ref_name(
                        schema,
                        &format!("{method_upper} {path} request body"),
                    )?)
                } else {
                    None
                }
            } else {
                None
            };

            let empty_map = Map::new();
            let content = operation
                .get("responses")
                .and_then(Value::as_object)
                .and_then(|responses| responses.get("200"))
                .and_then(Value::as_object)
                .and_then(|success| success.get("content"))
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let is_event_stream = content.contains_key("text/event-stream");

            let response_schema = if client_kind == "url" {
                let has_binary_image = content.iter().any(|(media_type, media_val)| {
                    media_type.starts_with("image/")
                        && media_val
                            .as_object()
                            .and_then(|m| m.get("schema"))
                            .and_then(Value::as_object)
                            .and_then(|s| s.get("format"))
                            .and_then(Value::as_str)
                            == Some("binary")
                });
                if method != "get" || request_body_present || is_event_stream || !has_binary_image {
                    return Err(format!(
                        "{method_upper} {path} URL client must be a GET with binary image responses and no request body"
                    ));
                }
                None
            } else {
                let media_key = if is_event_stream {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let schema = content
                    .get(media_key)
                    .and_then(Value::as_object)
                    .and_then(|media| media.get("schema"));
                Some(schema_ref_name(
                    schema,
                    &format!("{method_upper} {path} response"),
                )?)
            };

            operations.push(ClientOperation {
                client_name: client_name.to_string(),
                client_kind: client_kind.to_string(),
                path: path.clone(),
                method: method_upper,
                path_names,
                query_names,
                fixed_query,
                request_schema,
                request_body_present,
                response_schema,
                event_stream: is_event_stream,
                idempotent_retry: operation.get("x-tofu-idempotent-retry").is_some_and(truthy),
                timeout_ms: operation
                    .get("x-tofu-client-timeout-ms")
                    .filter(|val| !val.is_null())
                    .cloned(),
            });
        }
    }
    Ok(operations)
}

fn value_to_py_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn load(contract_yaml: &str, api_release_yaml: &str) -> Result<LoadedContract, String> {
    let document = load_yaml_unique(contract_yaml, CONTRACT)?;
    let api_major = parse_api_major(api_release_yaml)?;
    validate_document(&document, api_major)?;
    Ok(LoadedContract {
        document,
        api_major,
    })
}

fn validate_document(document: &Value, api_major: i64) -> Result<(), String> {
    let root =
        object(document, CONTRACT).map_err(|_| "conversation sync contract must be an object")?;
    if root.get("openapi").and_then(Value::as_str) != Some("3.1.0") {
        return Err("conversation sync contract must use OpenAPI 3.1.0".into());
    }
    if root.get("x-tofu-contract").and_then(Value::as_str) != Some("tofu.conversation-sync/v3") {
        return Err("unexpected conversation sync contract id".into());
    }
    let schemas = root
        .get("components")
        .and_then(Value::as_object)
        .and_then(|c| c.get("schemas"))
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
        .ok_or_else(|| "conversation sync contract has no schemas".to_string())?;
    let operations = client_operations(root, api_major)?;
    let event_op = operations
        .iter()
        .find(|op| op.client_name == "eventsUrl")
        .ok_or_else(|| "conversation sync contract must declare eventsUrl".to_string())?;
    if root
        .get("x-tofu-stream")
        .and_then(Value::as_object)
        .and_then(|s| s.get("eventSource"))
        .and_then(Value::as_str)
        != Some(event_op.path.as_str())
    {
        return Err("x-tofu-stream.eventSource must equal the eventsUrl path".into());
    }
    let mux_op = operations
        .iter()
        .find(|op| op.client_name == "multiplexedEventsUrl");
    if mux_op.is_none()
        || root
            .get("x-tofu-stream")
            .and_then(Value::as_object)
            .and_then(|s| s.get("multiplexedEventSource"))
            .and_then(Value::as_str)
            != mux_op.map(|op| op.path.as_str())
    {
        return Err(
            "x-tofu-stream.multiplexedEventSource must equal the multiplexedEventsUrl path".into(),
        );
    }
    command_retry_policy(root)?;
    validate_turn_document_owners(schemas)?;
    validate_cursor_lineage(root, schemas)?;
    Ok(())
}

/// Validate and render TypeScript from a pre-parsed JSON contract document
/// (used by Python tests exercising `render_typescript(document)` on in-memory
/// mutations of the loaded contract).
pub fn render_typescript_from_json(
    document_json: &str,
    api_release_yaml: &str,
) -> Result<String, String> {
    let document: Value = serde_json::from_str(document_json)
        .map_err(|error| format!("conversation-sync document JSON: {error}"))?;
    let api_major = parse_api_major(api_release_yaml)?;
    let loaded = LoadedContract {
        document,
        api_major,
    };
    render_typescript(&loaded)
}

pub fn render_rust_note_vocabulary(loaded: &LoadedContract) -> Result<String, String> {
    let root = object(&loaded.document, CONTRACT)?;
    let properties = root
        .get("components")
        .and_then(Value::as_object)
        .and_then(|c| c.get("schemas"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("TurnSystemNoteSegment"))
        .and_then(Value::as_object)
        .and_then(|t| t.get("properties"))
        .and_then(Value::as_object)
        .ok_or_else(|| "TurnSystemNoteSegment.properties missing".to_string())?;

    let render_const = |name: &str, prop: &str| -> Result<String, String> {
        let values = properties
            .get(prop)
            .and_then(Value::as_object)
            .and_then(|p| p.get("enum"))
            .and_then(Value::as_array)
            .ok_or_else(|| format!("TurnSystemNoteSegment.properties.{prop}.enum missing"))?;
        let mut literals = Vec::with_capacity(values.len());
        for value in values {
            literals.push(
                serde_json::to_string(value)
                    .map_err(|error| format!("encode note vocabulary literal: {error}"))?,
            );
        }
        Ok(format!(
            "pub(crate) const {name}: [&str; {}] = [{}];",
            values.len(),
            literals.join(", ")
        ))
    };

    Ok(format!(
        "//! AUTO-GENERATED by scripts/gen_conversation_sync_contract.py.\n\
         //! Canonical source: contracts/conversation_sync_v3.yaml.\n\
         {}\n\
         {}\n",
        render_const("NOTE_KINDS", "noteKind")?,
        render_const("NOTE_ACTIONS", "action")?,
    ))
}

pub fn render_rust_change_page(loaded: &LoadedContract) -> Result<String, String> {
    let root = object(&loaded.document, CONTRACT)?;
    let window = root
        .get("components")
        .and_then(Value::as_object)
        .and_then(|c| c.get("schemas"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("ConversationEventSubscription"))
        .and_then(Value::as_object)
        .and_then(|t| t.get("properties"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("windowBytes"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            "ConversationEventSubscription.properties.windowBytes missing".to_string()
        })?;
    let minimum = window
        .get("minimum")
        .and_then(Value::as_i64)
        .ok_or_else(|| "windowBytes.minimum must be an integer".to_string())?;
    let maximum = window
        .get("maximum")
        .and_then(Value::as_i64)
        .ok_or_else(|| "windowBytes.maximum must be an integer".to_string())?;

    Ok(format!(
        "//! AUTO-GENERATED by scripts/gen_conversation_sync_contract.py.\n\
         //! Canonical source: contracts/conversation_sync_v3.yaml.\n\
         //! `turn.sync.changes` `max_bytes` accepts a subscription's windowBytes.\n\
         pub(crate) const CHANGE_PAGE_MIN_BYTES: usize = {minimum};\n\
         pub(crate) const CHANGE_PAGE_MAX_BYTES: usize = {maximum};\n"
    ))
}

pub fn render_python(loaded: &LoadedContract) -> Result<String, String> {
    let root = object(&loaded.document, CONTRACT)?;
    let components = object(field(root, "components", CONTRACT)?, "components")?;
    let schemas = field(components, "schemas", "components")?;
    let empty_obj = Value::Object(Map::new());
    let parameters = components.get("parameters").unwrap_or(&empty_obj);
    let _ = command_retry_policy(root)?;
    let retry_policy = field(root, "x-tofu-command-retry", CONTRACT)?;
    let contract_id = string(field(root, "x-tofu-contract", CONTRACT)?, "x-tofu-contract")?;
    let stream_policy = root.get("x-tofu-stream").unwrap_or(&empty_obj);
    let paths = root.get("paths").unwrap_or(&empty_obj);

    let lines = [
        "\"\"\"AUTO-GENERATED by scripts/gen_conversation_sync_contract.py.".to_string(),
        String::new(),
        "Canonical source: contracts/conversation_sync_v3.yaml.".to_string(),
        "DO NOT EDIT BY HAND.".to_string(),
        "\"\"\"".to_string(),
        String::new(),
        "from __future__ import annotations".to_string(),
        String::new(),
        format!("CONTRACT_ID = {}", python_string(contract_id)),
        format!(
            "STREAM_POLICY = {}",
            python_pformat(stream_policy, 100, true)
        ),
        format!(
            "COMMAND_RETRY_POLICY = {}",
            python_pformat(retry_policy, 100, true)
        ),
        format!("OPENAPI_SCHEMAS = {}", python_pformat(schemas, 100, true)),
        format!(
            "OPENAPI_PARAMETERS = {}",
            python_pformat(parameters, 100, true)
        ),
        format!("OPENAPI_PATHS = {}", python_pformat(paths, 100, true)),
        String::new(),
        "__all__ = ['COMMAND_RETRY_POLICY', 'CONTRACT_ID', 'OPENAPI_PARAMETERS',".to_string(),
        "           'OPENAPI_PATHS', 'OPENAPI_SCHEMAS', 'STREAM_POLICY']".to_string(),
        String::new(),
    ];
    Ok(lines.join("\n"))
}

fn typescript_type(schema: &Value) -> Result<String, String> {
    let Some(map) = schema.as_object() else {
        return Ok("unknown".to_string());
    };
    if map.is_empty() {
        return Ok("unknown".to_string());
    }
    if let Some(Value::String(reference)) = map.get("$ref") {
        return Ok(reference
            .rsplit_once('/')
            .map_or(reference.as_str(), |(_, tail)| tail)
            .to_string());
    }
    if let Some(const_val) = map.get("const") {
        return python_json_compact(const_val);
    }
    if let Some(Value::Array(enum_vals)) = map.get("enum") {
        if !enum_vals.is_empty() {
            let mut parts = Vec::with_capacity(enum_vals.len());
            for item in enum_vals {
                parts.push(python_json_compact(item)?);
            }
            return Ok(parts.join(" | "));
        }
    }
    let variants = map
        .get("oneOf")
        .filter(|val| truthy(val))
        .or_else(|| map.get("anyOf"));
    if let Some(Value::Array(items)) = variants {
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(format!("({})", typescript_type(item)?));
        }
        return Ok(parts.join(" | "));
    }
    let kind = map.get("type").and_then(Value::as_str);
    match kind {
        Some("string") => return Ok("string".to_string()),
        Some("integer" | "number") => return Ok("number".to_string()),
        Some("boolean") => return Ok("boolean".to_string()),
        Some("null") => return Ok("null".to_string()),
        Some("array") => {
            let empty = Value::Object(Map::new());
            let items = map.get("items").unwrap_or(&empty);
            return Ok(format!("ReadonlyArray<{}>", typescript_type(items)?));
        }
        _ => {}
    }
    if kind == Some("object") || map.contains_key("properties") {
        let empty = Map::new();
        let properties = map
            .get("properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let required: HashSet<&str> = map
            .get("required")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut members = Vec::new();
        for (name, child) in properties {
            let optional = if required.contains(name.as_str()) {
                ""
            } else {
                "?"
            };
            let key_json = serde_json::to_string(name)
                .map_err(|error| format!("encode TS property key: {error}"))?;
            members.push(format!(
                "  {key_json}{optional}: {};",
                typescript_type(child)?
            ));
        }
        match map.get("additionalProperties") {
            Some(Value::Bool(true)) => {
                members.push("  [key: string]: unknown;".to_string());
            }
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
    Ok("unknown".to_string())
}

fn typescript_route(path: &str) -> Result<String, String> {
    if path.contains('`') || path.contains("${") {
        return Err(format!("unsupported characters in API path {path:?}"));
    }
    let bytes = path.as_bytes();
    let mut rendered = String::with_capacity(path.len() + 16);
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'{' {
            let start = index + 1;
            if start < bytes.len() && bytes[start].is_ascii_alphabetic() {
                let mut end = start + 1;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == b'}' {
                    rendered.push_str("${segment(");
                    rendered.push_str(&path[start..end]);
                    rendered.push_str(")}");
                    index = end + 1;
                    continue;
                }
            }
        }
        let ch = path[index..].chars().next().unwrap();
        rendered.push(ch);
        index += ch.len_utf8();
    }
    Ok(format!("`{rendered}`"))
}

fn typescript_request_route(operation: &ClientOperation) -> Result<String, String> {
    let route = typescript_route(&operation.path)?;
    if operation.fixed_query.is_empty() {
        return Ok(route);
    }
    Ok(format!(
        "{}?{}`",
        &route[..route.len() - 1],
        urlencode(&operation.fixed_query)
    ))
}

fn fixed_query_equals(actual: &[(String, String)], expected: &[(&str, &str)]) -> bool {
    if actual.len() != expected.len() {
        return false;
    }
    let actual_map: HashMap<&str, &str> = actual
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    expected.iter().all(|(k, v)| actual_map.get(*k) == Some(v))
}

fn render_typescript_client(document: &Object, api_major: i64) -> Result<String, String> {
    let operations = client_operations(document, api_major)?;
    let schemas = document
        .get("components")
        .and_then(Value::as_object)
        .and_then(|c| c.get("schemas"))
        .and_then(Value::as_object)
        .ok_or_else(|| "components.schemas missing".to_string())?;

    let mut interface_lines = vec!["export interface ConversationSyncApi {".to_string()];
    let mut implementation_lines = vec![
        "const segment = (value: string | number): string => encodeURIComponent(String(value));"
            .to_string(),
        String::new(),
        "export const conversationSyncApi = Object.freeze<ConversationSyncApi>({".to_string(),
    ];

    for operation in &operations {
        let name = operation.client_name.as_str();
        if !is_ts_identifier(name) {
            return Err(format!(
                "x-tofu-client is not a TypeScript identifier: {name:?}"
            ));
        }
        for param_name in &operation.path_names {
            if !is_ts_identifier(param_name) {
                return Err(format!(
                    "path parameter is not a TypeScript identifier: {param_name:?}"
                ));
            }
        }
        let mut params: Vec<String> = operation
            .path_names
            .iter()
            .map(|p| format!("{p}: string"))
            .collect();

        if operation.client_kind == "url" {
            if name != "turnImageUrl"
                || operation.path_names != ["conversationId", "turnId", "imageIndex"]
                || operation.query_names != ["projectionRevision", "ownerScope"]
                || !operation.fixed_query.is_empty()
                || operation.request_schema.is_some()
            {
                return Err(
                    "turnImageUrl must declare conversationId, turnId, imageIndex, projectionRevision, and ownerScope in order"
                        .into(),
                );
            }
            let url_params = [
                "conversationId: string",
                "turnId: string",
                "imageIndex: number",
                "projectionRevision: number",
                "ownerScope: string",
            ];
            interface_lines.push(format!("  {name}({}): string;", url_params.join(", ")));
            implementation_lines.extend([
                format!(
                    "  {name}(conversationId, turnId, imageIndex, projectionRevision, ownerScope) {{"
                ),
                format!(
                    "    const base = resolvePath({});",
                    typescript_route(&operation.path)?
                ),
                "    const query = [".to_string(),
                "      `projectionRevision=${encodeURIComponent(String(projectionRevision))}`,"
                    .to_string(),
                "      `ownerScope=${encodeURIComponent(ownerScope)}`,".to_string(),
                "    ].join('&');".to_string(),
                "    return `${base}?${query}`;".to_string(),
                "  },".to_string(),
            ]);
            continue;
        }

        let response_schema = operation
            .response_schema
            .as_deref()
            .ok_or_else(|| format!("{name} missing response schema"))?;

        if operation.event_stream && name == "multiplexedEventsUrl" {
            if !fixed_query_equals(&operation.fixed_query, &BROWSER_STREAM_FIXED_QUERY) {
                return Err(
                    "the browser EventSource must omit diagnostic bodies and provider replay"
                        .into(),
                );
            }
            if !operation.path_names.is_empty()
                || operation.query_names
                    != [
                        "streamClientId",
                        "streams",
                        "diagnosticPayload",
                        "providerReplayPayload",
                    ]
            {
                return Err(
                    "the multiplexed EventSource operation must declare streamClientId, streams, diagnosticPayload and providerReplayPayload in order"
                        .into(),
                );
            }
            interface_lines.push(format!(
                "  {name}(streamClientId: string, streams: ReadonlyArray<ConversationEventSubscription>): string;"
            ));
            implementation_lines.extend([
                format!("  {name}(streamClientId, streams) {{"),
                format!(
                    "    const base = resolvePath({});",
                    typescript_request_route(operation)?
                ),
                "    return `${base}&streamClientId=${encodeURIComponent(streamClientId)}`"
                    .to_string(),
                "      + `&streams=${encodeURIComponent(JSON.stringify(streams))}`;".to_string(),
                "  },".to_string(),
            ]);
            continue;
        }

        if operation.event_stream {
            if !fixed_query_equals(&operation.fixed_query, &BROWSER_STREAM_FIXED_QUERY) {
                return Err(
                    "the browser EventSource must omit diagnostic bodies and provider replay"
                        .into(),
                );
            }
            let expected_query_names = [
                "after",
                "streamClientId",
                "streamGeneration",
                "diagnosticPayload",
                "providerReplayPayload",
                "windowBytes",
                "cursorSource",
            ];
            if name != "eventsUrl" || operation.query_names != expected_query_names {
                return Err(
                    "the EventSource operation must declare after, streamClientId, streamGeneration, diagnosticPayload, providerReplayPayload, windowBytes, and cursorSource in order"
                        .into(),
                );
            }
            params.extend([
                "after?: string".to_string(),
                "streamClientId?: string".to_string(),
                "streamGeneration?: number".to_string(),
                "catchUp?: { windowBytes?: number; cursorSource?: 'snapshot' }".to_string(),
            ]);
            interface_lines.push(format!("  {name}({}): string;", params.join(", ")));
            let mut impl_params = operation.path_names.clone();
            impl_params.extend([
                "after = ''".to_string(),
                "streamClientId = ''".to_string(),
                "streamGeneration = 0".to_string(),
                "catchUp = {}".to_string(),
            ]);
            implementation_lines.extend([
                format!("  {name}({}) {{", impl_params.join(", ")),
                format!(
                    "    const base = resolvePath({});",
                    typescript_request_route(operation)?
                ),
                "    const query = [".to_string(),
                "      after ? `after=${encodeURIComponent(after)}` : '',".to_string(),
                "      streamClientId".to_string(),
                "        ? `streamClientId=${encodeURIComponent(streamClientId)}` : '',"
                    .to_string(),
                "      streamGeneration > 0".to_string(),
                "        ? `streamGeneration=${encodeURIComponent(String(streamGeneration))}` : '',"
                    .to_string(),
                "      catchUp.windowBytes".to_string(),
                "        ? `windowBytes=${encodeURIComponent(String(catchUp.windowBytes))}` : '',"
                    .to_string(),
                "      catchUp.cursorSource".to_string(),
                "        ? `cursorSource=${encodeURIComponent(catchUp.cursorSource)}` : '',"
                    .to_string(),
                "    ].filter(Boolean).join('&');".to_string(),
                "    return query ? `${base}&${query}` : base;".to_string(),
                "  },".to_string(),
            ]);
            continue;
        }

        let fixed_keys: HashSet<&str> = operation
            .fixed_query
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        let dynamic_query_names: Vec<&str> = operation
            .query_names
            .iter()
            .map(String::as_str)
            .filter(|q| !fixed_keys.contains(q))
            .collect();

        if name == "roundDirectory" {
            if operation.query_names != ["laneId", "syncSeq", "offset", "limit", "anchorTurnId"]
                || !operation.fixed_query.is_empty()
                || operation.request_schema.is_some()
            {
                return Err("roundDirectory requires an owner/lane/head rank fence".into());
            }
            interface_lines.push(format!(
                "  {name}(conversationId: string, laneId: string, syncSeq: number, offset?: number, limit?: number, anchorTurnId?: string, options?: RequestOptions): Promise<{response_schema}>;"
            ));
            implementation_lines.extend([
                format!(
                    "  async {name}(conversationId, laneId, syncSeq, offset = 0, limit = 50, anchorTurnId = undefined, options = {{}}) {{"
                ),
                format!("    const base = {};", typescript_request_route(operation)?),
                "    const value = await request<unknown>(base, {".to_string(),
                "      ...options, method: 'GET',".to_string(),
                "      query: { laneId, syncSeq, offset, limit, ...(anchorTurnId ? { anchorTurnId } : {}) },"
                    .to_string(),
                "    });".to_string(),
                format!(
                    "    return assertConversationSyncSchema<{response_schema}>('{response_schema}', value);"
                ),
                "  },".to_string(),
            ]);
            continue;
        }

        if name == "turnPage" {
            let expected_query_names = [
                "laneId",
                "syncSeq",
                "cursor",
                "beforeOrdinal",
                "limit",
                "windowBytes",
                "toolPayload",
                "segmentPayload",
                "providerReplayPayload",
            ];
            let expected_fixed = [
                ("segmentPayload", "refs"),
                ("toolPayload", "lazy"),
                ("providerReplayPayload", "none"),
            ];
            if operation.query_names != expected_query_names
                || !fixed_query_equals(&operation.fixed_query, &expected_fixed)
                || operation.request_schema.is_some()
            {
                return Err(
                    "turnPage must declare laneId, syncSeq, cursor, beforeOrdinal, limit, and the fixed refs segmentPayload in order"
                        .into(),
                );
            }
            params.extend([
                "laneId: string".to_string(),
                "syncSeq: number".to_string(),
                "beforeOrdinal?: number".to_string(),
                "limit?: number".to_string(),
                "options?: RequestOptions".to_string(),
            ]);
            interface_lines.push(format!(
                "  {name}({}): Promise<{response_schema}>;",
                params.join(", ")
            ));
            let mut impl_params = operation.path_names.clone();
            impl_params.extend([
                "laneId".to_string(),
                "syncSeq".to_string(),
                "beforeOrdinal = undefined".to_string(),
                "limit = 64".to_string(),
                "options = {}".to_string(),
            ]);
            implementation_lines.extend([
                format!("  async {name}({}) {{", impl_params.join(", ")),
                format!(
                    "    const base = resolvePath({});",
                    typescript_request_route(operation)?
                ),
                "    const { query: selectors, ...requestOptions } = options;".to_string(),
                "    const query = [".to_string(),
                "      `laneId=${encodeURIComponent(laneId)}` ,".to_string(),
                "      `syncSeq=${encodeURIComponent(String(syncSeq))}` ,".to_string(),
                "      Number.isInteger(beforeOrdinal)".to_string(),
                "        ? `beforeOrdinal=${encodeURIComponent(String(beforeOrdinal))}` : '',"
                    .to_string(),
                "      Number.isInteger(limit)".to_string(),
                "        ? `limit=${encodeURIComponent(String(limit))}` : '',".to_string(),
                "      selectors?.windowBytes === undefined ? \"\"".to_string(),
                "        : `windowBytes=${encodeURIComponent(String(selectors.windowBytes))}`,"
                    .to_string(),
                "      selectors?.cursor === undefined ? \"\"".to_string(),
                "        : `cursor=${encodeURIComponent(String(selectors.cursor))}`,".to_string(),
                "    ].filter(Boolean).join('&');".to_string(),
                "    const value = await request<unknown>(".to_string(),
                "      `${base}&${query}`,".to_string(),
                "      { ...requestOptions, method: 'GET' },".to_string(),
                "    );".to_string(),
                format!(
                    "    return assertConversationSyncSchema<{response_schema}>('{response_schema}', value);"
                ),
                "  },".to_string(),
            ]);
            continue;
        }

        if name == "inspectToolEffect" {
            if operation.path_names != ["conversationId", "turnId", "operationId"]
                || operation.query_names != ["ownerScope"]
                || !operation.fixed_query.is_empty()
                || operation.request_schema.is_some()
            {
                return Err(
                    "inspectToolEffect requires an exact occurrence and owner fence".into(),
                );
            }
            interface_lines.push(format!(
                "  {name}(conversationId: string, turnId: string, operationId: string, ownerScope: string, options?: RequestOptions): Promise<{response_schema}>;"
            ));
            implementation_lines.extend([
                format!(
                    "  async {name}(conversationId, turnId, operationId, ownerScope, options = {{}}) {{"
                ),
                format!("    const base = {};", typescript_request_route(operation)?),
                "    const value = await request<unknown>(base, {".to_string(),
                "      ...options, method: 'GET', query: { ownerScope },".to_string(),
                "    });".to_string(),
                format!(
                    "    return assertConversationSyncSchema<{response_schema}>('{response_schema}', value);"
                ),
                "  },".to_string(),
            ]);
            continue;
        }

        if name == "turnToolResult" {
            if operation.path_names != ["conversationId", "turnId", "roundIndex"]
                || operation.query_names != ["projectionRevision", "ownerScope"]
                || !operation.fixed_query.is_empty()
                || operation.request_schema.is_some()
            {
                return Err("turnToolResult requires an exact owner/revision fence".into());
            }
            interface_lines.push(format!(
                "  {name}(conversationId: string, turnId: string, roundIndex: number, projectionRevision: number, ownerScope: string, options?: RequestOptions): Promise<{response_schema}>;"
            ));
            implementation_lines.extend([
                format!(
                    "  async {name}(conversationId, turnId, roundIndex, projectionRevision, ownerScope, options = {{}}) {{"
                ),
                format!("    const base = {};", typescript_request_route(operation)?),
                "    const value = await request<unknown>(base, {".to_string(),
                "      ...options, method: 'GET',".to_string(),
                "      query: { projectionRevision, ownerScope },".to_string(),
                "    });".to_string(),
                format!(
                    "    return assertConversationSyncSchema<{response_schema}>('{response_schema}', value);"
                ),
                "  },".to_string(),
            ]);
            continue;
        }

        if name == "snapshot" {
            if dynamic_query_names != ["windowLimit", "windowBytes"] {
                return Err(
                    "snapshot requires the declared optional viewport window selectors".into(),
                );
            }
            interface_lines.push(format!(
                "  {name}(conversationId: string, options?: RequestOptions): Promise<{response_schema}>;"
            ));
            implementation_lines.extend([
                "  async snapshot(conversationId, options = {}) {".to_string(),
                "    const { query: selectors, ...requestOptions } = options;".to_string(),
                format!("    const base = {};", typescript_request_route(operation)?),
                "    const query = [\"windowLimit\", \"windowBytes\"].flatMap((name) =>".to_string(),
                "      selectors?.[name] === undefined ? []".to_string(),
                "        : [`${name}=${encodeURIComponent(String(selectors[name]))}`],"
                    .to_string(),
                "    ).join('&');".to_string(),
                "    const value = await request<unknown>(".to_string(),
                "      query ? `${base}&${query}` : base,".to_string(),
                "      { ...requestOptions, method: 'GET' },".to_string(),
                "    );".to_string(),
                format!(
                    "    return assertConversationSyncSchema<{response_schema}>('{response_schema}', value);"
                ),
                "  },".to_string(),
            ]);
            continue;
        } else if !dynamic_query_names.is_empty() {
            return Err(format!(
                "non-stream client query parameters need an explicit generator policy: {name}"
            ));
        }

        if let Some(req_schema) = &operation.request_schema {
            params.push(format!("body: {req_schema}"));
        }
        params.push("options?: RequestOptions".to_string());
        interface_lines.push(format!(
            "  {name}({}): Promise<{response_schema}>;",
            params.join(", ")
        ));

        let mut impl_params = operation.path_names.clone();
        if operation.request_schema.is_some() {
            impl_params.push("body".to_string());
        }
        impl_params.push("options = {}".to_string());
        implementation_lines.push(format!("  async {name}({}) {{", impl_params.join(", ")));

        if let Some(req_schema) = &operation.request_schema {
            let validator = if operation.idempotent_retry {
                "snapshotConversationCommand"
            } else {
                "assertConversationSyncSchema"
            };
            implementation_lines.push(format!(
                "    const command = {validator}<{req_schema}>('{req_schema}', body);"
            ));
        }

        let mut request_options = vec![
            "...options".to_string(),
            format!("method: '{}'", operation.method),
        ];
        if operation.request_schema.is_some() {
            request_options.push("json: command".to_string());
        } else if operation.request_body_present {
            request_options.push("json: {}".to_string());
        }
        if let Some(timeout_val) = &operation.timeout_ms {
            let timeout = timeout_val
                .as_i64()
                .filter(|v| *v >= 0)
                .ok_or_else(|| format!("{name} has an invalid x-tofu-client-timeout-ms"))?;
            request_options.push(format!("timeout: {timeout}"));
        }

        let route = typescript_request_route(operation)?;
        let options_line = format!("      {{ {} }},", request_options.join(", "));
        if operation.idempotent_retry {
            let has_command_id = operation
                .request_schema
                .as_deref()
                .and_then(|req_name| schemas.get(req_name))
                .and_then(Value::as_object)
                .and_then(|schema| schema.get("required"))
                .and_then(Value::as_array)
                .map(|req| req.iter().any(|item| item.as_str() == Some("commandId")))
                .unwrap_or(false);
            if !has_command_id {
                return Err(format!(
                    "{name} requests idempotent retry without required commandId"
                ));
            }
            implementation_lines
                .push("    const value = await idempotentCommand(() => request<unknown>(".into());
            implementation_lines.push(format!("      {route},"));
            implementation_lines.push(options_line);
            implementation_lines.push("    ), command, options);".to_string());
        } else {
            implementation_lines.push("    const value = await request<unknown>(".to_string());
            implementation_lines.push(format!("      {route},"));
            implementation_lines.push(options_line);
            implementation_lines.push("    );".to_string());
        }
        implementation_lines.extend([
            format!(
                "    return assertConversationSyncSchema<{response_schema}>('{response_schema}', value);"
            ),
            "  },".to_string(),
        ]);
    }

    interface_lines.push("}".to_string());
    implementation_lines.push("});".to_string());

    let mut all = interface_lines;
    all.push(String::new());
    all.extend(implementation_lines);
    Ok(all.join("\n"))
}

pub fn render_typescript(loaded: &LoadedContract) -> Result<String, String> {
    let root = object(&loaded.document, CONTRACT)?;
    let schemas_val = field(
        object(field(root, "components", CONTRACT)?, "components")?,
        "schemas",
        "components",
    )?;
    let schemas = object(schemas_val, "components.schemas")?;
    let _ = command_retry_policy(root)?;
    let retry_policy_val = field(root, "x-tofu-command-retry", CONTRACT)?;
    let contract_id = field(root, "x-tofu-contract", CONTRACT)?;
    let empty_obj = Value::Object(Map::new());
    let stream_policy = root.get("x-tofu-stream").unwrap_or(&empty_obj);

    let contract_id_json = serde_json::to_string(contract_id)
        .map_err(|error| format!("encode contract id: {error}"))?;
    let stream_json = serde_json::to_string_pretty(stream_policy)
        .map_err(|error| format!("encode stream policy: {error}"))?;
    let retry_json = serde_json::to_string_pretty(retry_policy_val)
        .map_err(|error| format!("encode retry policy: {error}"))?;
    let schemas_json = python_json_pretty_sorted(schemas_val)?;

    let mut lines = vec![
        "/* AUTO-GENERATED by scripts/gen_conversation_sync_contract.py.".to_string(),
        " * Canonical source: contracts/conversation_sync_v3.yaml.".to_string(),
        " * DO NOT EDIT BY HAND.".to_string(),
        " */".to_string(),
        "import { request, resolvePath, type RequestOptions } from './transport';".to_string(),
        String::new(),
        format!("export const CONVERSATION_SYNC_CONTRACT_ID = {contract_id_json} as const;"),
        format!("export const CONVERSATION_SYNC_STREAM_POLICY = {stream_json} as const;"),
        format!("export const CONVERSATION_SYNC_COMMAND_RETRY_POLICY = {retry_json} as const;"),
        format!("export const CONVERSATION_SYNC_SCHEMAS = {schemas_json} as const;"),
        String::new(),
    ];
    for (name, schema) in schemas {
        lines.push(format!(
            "export type {name} = {};",
            typescript_type(schema)?
        ));
        lines.push(String::new());
    }
    let client_source = format!(
        "{}\n\n{}",
        TS_CLIENT_RUNTIME.trim(),
        render_typescript_client(root, loaded.api_major)?
    );
    lines.push(client_source);
    lines.push(String::new());
    Ok(lines.join("\n"))
}

const TS_CLIENT_RUNTIME: &str = r#"
type ContractSchema = Record<string, unknown>;

function record(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown> : null;
}

function schemaRefName(ref: string): string {
  const prefix = '#/components/schemas/';
  if (!ref.startsWith(prefix)) throw new Error(`Unsupported contract reference ${ref}`);
  return ref.slice(prefix.length);
}

function jsonValuesEqual(left: unknown, right: unknown): boolean {
  if (left === right) return true;
  if (Array.isArray(left) || Array.isArray(right)) {
    return Array.isArray(left) && Array.isArray(right)
      && left.length === right.length
      && left.every((item, index) => jsonValuesEqual(item, right[index]));
  }
  const leftObject = record(left);
  const rightObject = record(right);
  if (!leftObject || !rightObject) return false;
  const fields = Object.keys(leftObject);
  return fields.length === Object.keys(rightObject).length
    && fields.every((field) => Object.prototype.hasOwnProperty.call(rightObject, field)
      && jsonValuesEqual(leftObject[field], rightObject[field]));
}

// JSON Schema lengths count code points, not UTF-16 units; avoid allocating an array.
function stringLength(schema: ContractSchema, value: string): number {
  if (typeof schema.minLength !== 'number' && typeof schema.maxLength !== 'number') {
    return value.length;
  }
  let length = 0;
  for (let index = 0; index < value.length; index += 1) {
    if (value.codePointAt(index)! > 0xffff) index += 1;
    length += 1;
  }
  return length;
}

function isValidNode(schemaValue: unknown, value: unknown): boolean {
  const schema = record(schemaValue) ?? {};
  const ref = typeof schema.$ref === 'string' ? schema.$ref : '';
  if (ref) {
    const name = schemaRefName(ref);
    const target = (CONVERSATION_SYNC_SCHEMAS as Record<string, unknown>)[name];
    return target !== undefined && isValidNode(target, value);
  }
  if (Array.isArray(schema.oneOf)) {
    let matches = 0;
    for (const item of schema.oneOf) {
      if (isValidNode(item, value)) {
        matches += 1;
        if (matches > 1) return false;
      }
    }
    return matches === 1;
  }
  if (Array.isArray(schema.anyOf)) {
    return schema.anyOf.some((item) => isValidNode(item, value));
  }
  if (Object.prototype.hasOwnProperty.call(schema, 'const')
      && !jsonValuesEqual(value, schema.const)) {
    return false;
  }
  if (Array.isArray(schema.enum)
      && !schema.enum.some((choice) => jsonValuesEqual(value, choice))) return false;

  const kind = schema.type;
  if (kind === 'null') return value === null;
  if (kind === 'string') {
    if (typeof value !== 'string') return false;
    const length = stringLength(schema, value);
    return (typeof schema.minLength !== 'number' || length >= schema.minLength)
      && (typeof schema.maxLength !== 'number' || length <= schema.maxLength)
      && (typeof schema.pattern !== 'string' || (new RegExp(schema.pattern)).test(value));
  }
  if (kind === 'integer' || kind === 'number') {
    return typeof value === 'number'
      && Number.isFinite(value)
      && (kind !== 'integer' || Number.isInteger(value))
      && (typeof schema.minimum !== 'number' || value >= schema.minimum)
      && (typeof schema.maximum !== 'number' || value <= schema.maximum);
  }
  if (kind === 'boolean') return typeof value === 'boolean';
  if (kind === 'array') {
    if (!Array.isArray(value)) return false;
    if (typeof schema.maxItems === 'number' && value.length > schema.maxItems) {
      return false;
    }
    return value.every((item) => isValidNode(schema.items, item));
  }
  if (kind === 'object' || schema.properties) {
    const object = record(value);
    if (!object) return false;
    const fields = Object.keys(object);
    if (typeof schema.minProperties === 'number'
        && fields.length < schema.minProperties) return false;
    if (typeof schema.maxProperties === 'number'
        && fields.length > schema.maxProperties) return false;

    const propertyNames = record(schema.propertyNames);
    if (propertyNames
        && fields.some((field) => !isValidNode(propertyNames, field))) return false;
    const required = Array.isArray(schema.required) ? schema.required : [];
    for (const field of required) {
      if (typeof field === 'string'
          && !Object.prototype.hasOwnProperty.call(object, field)) return false;
    }

    const properties = record(schema.properties) ?? {};
    const additionalSchema = record(schema.additionalProperties);
    for (const field of fields) {
      if (Object.prototype.hasOwnProperty.call(properties, field)) {
        if (!isValidNode(properties[field], object[field])) return false;
      } else if (schema.additionalProperties === false) {
        return false;
      } else if (additionalSchema && !isValidNode(additionalSchema, object[field])) {
        return false;
      }
    }
    return true;
  }
  return true;
}

function validateNode(schemaValue: unknown, value: unknown, path: string): string[] {
  const schema = record(schemaValue) ?? {};
  const ref = typeof schema.$ref === 'string' ? schema.$ref : '';
  if (ref) {
    const name = schemaRefName(ref);
    const target = (CONVERSATION_SYNC_SCHEMAS as Record<string, unknown>)[name];
    return target ? validateNode(target, value, path) : [`${path}: unknown schema ${name}`];
  }
  if (Array.isArray(schema.oneOf)) {
    const matches = schema.oneOf.filter((item) => validateNode(item, value, path).length === 0);
    return matches.length === 1 ? [] : [`${path}: expected exactly one contract variant`];
  }
  if (Array.isArray(schema.anyOf)) {
    return schema.anyOf.some((item) => validateNode(item, value, path).length === 0)
      ? [] : [`${path}: expected a contract variant`];
  }
  if (Object.prototype.hasOwnProperty.call(schema, 'const')
      && !jsonValuesEqual(value, schema.const)) {
    return [`${path}: expected ${JSON.stringify(schema.const)}`];
  }
  if (Array.isArray(schema.enum)
      && !schema.enum.some((choice) => jsonValuesEqual(value, choice))) {
    return [`${path}: value is outside the declared vocabulary`];
  }
  const kind = schema.type;
  if (kind === 'null') return value === null ? [] : [`${path}: expected null`];
  if (kind === 'string') {
    if (typeof value !== 'string') return [`${path}: expected string`];
    const length = stringLength(schema, value);
    if (typeof schema.minLength === 'number' && length < schema.minLength) {
      return [`${path}: string is shorter than ${schema.minLength}`];
    }
    if (typeof schema.maxLength === 'number' && length > schema.maxLength) {
      return [`${path}: string is longer than ${schema.maxLength}`];
    }
    if (typeof schema.pattern === 'string' && !(new RegExp(schema.pattern)).test(value)) {
      return [`${path}: string does not match the declared pattern`];
    }
    return [];
  }
  if (kind === 'integer' || kind === 'number') {
    if (typeof value !== 'number' || !Number.isFinite(value)
        || (kind === 'integer' && !Number.isInteger(value))) {
      return [`${path}: expected ${kind}`];
    }
    if (typeof schema.minimum === 'number' && value < schema.minimum) {
      return [`${path}: number is below ${schema.minimum}`];
    }
    if (typeof schema.maximum === 'number' && value > schema.maximum) {
      return [`${path}: number is above ${schema.maximum}`];
    }
    return [];
  }
  if (kind === 'boolean') return typeof value === 'boolean' ? [] : [`${path}: expected boolean`];
  if (kind === 'array') {
    if (!Array.isArray(value)) return [`${path}: expected array`];
    if (typeof schema.maxItems === 'number' && value.length > schema.maxItems) {
      return [`${path}: array exceeds ${schema.maxItems} items`];
    }
    const errors: string[] = [];
    value.forEach((item, index) => errors.push(...validateNode(schema.items, item, `${path}[${index}]`)));
    return errors;
  }
  if (kind === 'object' || schema.properties) {
    const object = record(value);
    if (!object) return [`${path}: expected object`];
    const properties = record(schema.properties) ?? {};
    const required = Array.isArray(schema.required) ? schema.required : [];
    const errors: string[] = [];
    if (typeof schema.minProperties === 'number'
        && Object.keys(object).length < schema.minProperties) {
      errors.push(`${path}: object has too few properties`);
    }
    if (typeof schema.maxProperties === 'number'
        && Object.keys(object).length > schema.maxProperties) {
      errors.push(`${path}: object has too many properties`);
    }
    const propertyNames = record(schema.propertyNames);
    if (propertyNames) {
      for (const field of Object.keys(object)) {
        errors.push(...validateNode(propertyNames, field, `${path}.${field}`));
      }
    }
    for (const field of required) {
      if (typeof field === 'string' && !Object.prototype.hasOwnProperty.call(object, field)) {
        errors.push(`${path}.${field}: required`);
      }
    }
    for (const [field, child] of Object.entries(properties)) {
      if (Object.prototype.hasOwnProperty.call(object, field)) {
        errors.push(...validateNode(child, object[field], `${path}.${field}`));
      }
    }
    if (schema.additionalProperties === false) {
      for (const field of Object.keys(object)) {
        if (!Object.prototype.hasOwnProperty.call(properties, field)) {
          errors.push(`${path}.${field}: undeclared field`);
        }
      }
    } else {
      const additionalSchema = record(schema.additionalProperties);
      if (additionalSchema) {
        for (const [field, child] of Object.entries(object)) {
          if (!Object.prototype.hasOwnProperty.call(properties, field)) {
            errors.push(...validateNode(additionalSchema, child, `${path}.${field}`));
          }
        }
      }
    }
    return errors;
  }
  return [];
}

export class ConversationSyncContractError extends Error {
  readonly schemaName: string;
  readonly violations: readonly string[];

  constructor(schemaName: string, violations: readonly string[]) {
    super(`${schemaName} contract violation: ${violations.slice(0, 3).join('; ')}`);
    this.name = 'ConversationSyncContractError';
    this.schemaName = schemaName;
    this.violations = violations;
  }
}

export function assertConversationSyncSchema<T>(schemaName: string, value: unknown): T {
  const schema = (CONVERSATION_SYNC_SCHEMAS as Record<string, unknown>)[schemaName];
  if (!schema) throw new ConversationSyncContractError(schemaName, ['schema is not registered']);
  if (isValidNode(schema, value)) return value as T;
  const violations = validateNode(schema, value, '$');
  if (violations.length) throw new ConversationSyncContractError(schemaName, violations);
  return value as T;
}

function snapshotConversationCommand<T>(schemaName: string, value: unknown): T {
  const validated = assertConversationSyncSchema<T>(schemaName, value);
  // Retry the exact accepted document even if application code mutates its
  // original object while the first network attempt is in flight.
  return JSON.parse(JSON.stringify(validated)) as T;
}

export const decodeConversationSyncSnapshot = (value: unknown): ConversationSyncSnapshot =>
  assertConversationSyncSchema<ConversationSyncSnapshot>('ConversationSyncSnapshot', value);

export const decodeConversationSyncEvent = (value: unknown): ConversationSyncEvent =>
  assertConversationSyncSchema<ConversationSyncEvent>('ConversationSyncEvent', value);

export const decodeConversationInvalidation = (value: unknown): ConversationInvalidation =>
  assertConversationSyncSchema<ConversationInvalidation>('ConversationInvalidation', value);

const RETRYABLE_COMMAND_HTTP_STATUSES = new Set<number>(
  CONVERSATION_SYNC_COMMAND_RETRY_POLICY.httpStatuses,
);
const RETRYABLE_COMMAND_STORAGE_CODES = new Set<string>(
  CONVERSATION_SYNC_COMMAND_RETRY_POLICY.storageCodes,
);
const RETRYABLE_COMMAND_TRANSPORT_CODES = new Set<string>(
  CONVERSATION_SYNC_COMMAND_RETRY_POLICY.transportCodes,
);

function commandFailureCode(error: unknown): string {
  const failure = record(error) ?? {};
  const body = record(failure.body) ?? {};
  const bodyError = record(body.error);
  const envelope = record(failure.envelope);
  return String(envelope?.storageCode ?? bodyError?.storageCode
    ?? body.storageCode ?? envelope?.kind ?? bodyError?.kind ?? '');
}

function retryableCommandFailure(
  error: unknown, options: RequestOptions,
): boolean {
  if (options.signal?.aborted) return false;
  const failure = record(error) ?? {};
  const status = Number(failure.status || 0);
  const transportCode = String(failure.code || '');
  return RETRYABLE_COMMAND_HTTP_STATUSES.has(status)
    || RETRYABLE_COMMAND_STORAGE_CODES.has(commandFailureCode(error))
    || RETRYABLE_COMMAND_TRANSPORT_CODES.has(transportCode);
}

function abortReason(signal?: AbortSignal): Error {
  if (signal?.reason instanceof Error) return signal.reason;
  const error = new Error('The conversation command was aborted.');
  error.name = 'AbortError';
  return error;
}

async function waitForRetry(delayMs: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) throw abortReason(signal);
  await new Promise<void>((resolve, reject) => {
    const finish = (): void => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    };
    const timer = setTimeout(finish, delayMs);
    const onAbort = (): void => {
      clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
      reject(abortReason(signal));
    };
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}

async function idempotentCommand<T>(
  send: () => Promise<T>, body: { commandId: string }, options: RequestOptions,
): Promise<T> {
  const policy = CONVERSATION_SYNC_COMMAND_RETRY_POLICY;
  for (let attempt = 0; attempt < policy.maxAttempts; attempt += 1) {
    try {
      return await send();
    } catch (error) {
      const failure = record(error) ?? {};
      if (!retryableCommandFailure(error, options)
          || attempt + 1 >= policy.maxAttempts) throw error;
      const bodyValue = record(failure.body) ?? {};
      const declaredRetryAfter = Number(bodyValue.retryAfterMs || 0)
        || Number(bodyValue.retryAfter || 0) * 1000;
      const exponentialDelay = policy.baseDelayMs * (2 ** attempt);
      const jitter = 1 + ((Math.random() * 2 - 1) * policy.jitterRatio);
      const delay = declaredRetryAfter > 0
        ? declaredRetryAfter
        : Math.round(exponentialDelay * jitter);
      await waitForRetry(
        Math.max(policy.minDelayMs, Math.min(policy.maxDelayMs, delay)),
        options.signal,
      );
    }
  }
  throw new Error(`Command ${body.commandId} retry loop exited unexpectedly`);
}
"#;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use crate::output;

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
        let release_yaml =
            fs::read_to_string(root.join(API_RELEASE_CONTRACT)).expect("read release");
        let loaded = load(&contract_yaml, &release_yaml).expect("load contract");

        let rust_notes = output::rustfmt(
            root,
            RUST_NOTE_VOCABULARY_OUTPUT,
            render_rust_note_vocabulary(&loaded).unwrap(),
        )
        .unwrap();
        let rust_change_page = output::rustfmt(
            root,
            RUST_CHANGE_PAGE_OUTPUT,
            render_rust_change_page(&loaded).unwrap(),
        )
        .unwrap();
        let cases = [
            (PYTHON_OUTPUT, render_python(&loaded).unwrap()),
            (RUST_NOTE_VOCABULARY_OUTPUT, rust_notes),
            (RUST_CHANGE_PAGE_OUTPUT, rust_change_page),
            (TYPESCRIPT_OUTPUT, render_typescript(&loaded).unwrap()),
        ];
        for (path, rendered) in cases {
            let committed = fs::read_to_string(root.join(path))
                .unwrap_or_else(|error| panic!("read {path}: {error}"));
            assert_eq!(rendered, committed, "byte mismatch in {path}");
        }
    }

    #[test]
    fn rejects_invalid_retry_duplicate_keys_and_undeclared_fixed_query() {
        let root = repo_root();
        let contract_yaml = fs::read_to_string(root.join(CONTRACT)).expect("read contract");
        let release_yaml =
            fs::read_to_string(root.join(API_RELEASE_CONTRACT)).expect("read release");

        let dup = format!("{contract_yaml}\nopenapi: 3.1.0\n");
        assert!(load(&dup, &release_yaml).is_err());

        let mut loaded = load(&contract_yaml, &release_yaml).unwrap();
        loaded.document["x-tofu-command-retry"]["maxAttempts"] = Value::from(1);
        let err = render_typescript(&loaded).unwrap_err();
        assert!(err.contains("maxAttempts"), "{err}");

        let mut loaded = load(&contract_yaml, &release_yaml).unwrap();
        loaded.document["paths"]["/api/v4/conversations/{conversationId}/sync"]["get"]
            ["x-tofu-client-fixed-query"] = serde_json::json!({"undeclared": "refs"});
        let err = render_typescript(&loaded).unwrap_err();
        assert!(err.contains("fixes undeclared query"), "{err}");
    }
}
