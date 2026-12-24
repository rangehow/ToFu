//! `contracts/api_v1.yaml` -> `packages/tofu-api-contracts/src/generated_api_v1.rs`
//! and `contracts/api_endpoint_index_v1.json`.
//!
//! Mapping from the JSON Schema subset the contract uses (shape only; value
//! constraints such as lengths, bounds and patterns stay validated by the server):
//!   * `type: object` with `properties`: a struct. A required property is a
//!     plain field, an optional one `Option<T>` omitted when absent; an optional
//!     property that also admits `null` is `Option<Option<T>>` so absent and
//!     null stay different. Unless `additionalProperties: false`, unknown keys
//!     are kept in a flattened `extra` map, so a decode/encode round trip never
//!     drops fields.
//!   * `type: object` without properties: a map of the `additionalProperties`
//!     schema.
//!   * a string `enum`: a Rust enum with one renamed variant per value.
//!   * `type: [T, "null"]`, or `anyOf`/`oneOf` of one schema and
//!     `{type: null}`: `Option<T>`.
//!   * `array`: `Vec<items>`; `integer`: `i64`; `number`:
//!     `serde_json::Number` (keeps `1` and `1.0` distinct); `string`,
//!     `const` strings: `String`; `boolean`: `bool`.
//!   * Any other union (`oneOf`/`anyOf`/`allOf` of several schemas, mixed
//!     type lists) or an empty schema: `serde_json::Value`. Union variants are
//!     not distinguishable by shape without a declared discriminator, and an
//!     untagged guess could silently drop fields.
//!
//! Named items: one per `components.schemas` entry, one per local `$defs`
//! target reached through a `#/paths/...` reference, and — for operations
//! listed in `EMITTED_INLINE_OPERATIONS` — `<Op>Params` (path and query
//! parameters), `<Op>Request` (JSON request body), and non-`$ref`
//! `<Op>Response<status>` (JSON response bodies). A struct field whose type
//! reaches its own struct again is boxed.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::json::{array, field, integer, object, string, truthy, Object};
use crate::names::{doc_text, rust_field_name, rust_string, rust_type_name};
use tofu_api_contracts::route_registry::RouteRegistration;

pub const CONTRACT: &str = "contracts/api_v1.yaml";
pub const PATHS_DIR: &str = "contracts/api_v1_paths";
pub const PATHS_MANIFEST: &str = "contracts/api_v1_paths/manifest.json";
pub const PATHS_CONTRACT: &str = PATHS_MANIFEST;
pub const CONTRACT_ID: &str = "tofu.api-contract/v1";
pub const RUST_OUTPUT: &str = "packages/tofu-api-contracts/src/generated_api_v1.rs";
pub const INDEX_OUTPUT: &str = "contracts/api_endpoint_index_v1.json";
/// The index's `$comment`.
pub const INDEX_COMMENT: &str =
    "AUTO-GENERATED from packages/tofu-api-contracts/src/route_registry.rs \
by tofu-xtask contracts (packages/tofu-xtask). DO NOT EDIT.";

/// Operations whose inline per-operation DTOs (`<Op>Params`, `<Op>Request`,
/// non-`$ref` `<Op>Response<status>`) are actively imported by Rust crates.
///
/// All other published operations rely on `OPERATIONS` plus the reusable
/// `components.schemas` types (`Problem`, `ErrorEnvelope`, `Trading*`,
/// `ConversationSyncV3*`, etc.), avoiding ~50k LOC of unused per-operation
/// DTOs and thousands of redundant `ResponseN{4xx,5xx} = Problem` aliases.
const EMITTED_INLINE_OPERATIONS: &[&str] = &[
    "getTradingProviderMarketHistory",
    "getTradingReplayPerformance",
];

const METHODS: &[&str] = &[
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];
const VALUE: &str = "serde_json::Value";
const JSON_MEDIA: &[&str] = &["application/json", "application/problem+json"];

#[cfg(test)]
pub fn load(text: &str) -> Result<Value, String> {
    let contract: Value =
        serde_yaml::from_str(text).map_err(|error| format!("{CONTRACT}: {error}"))?;
    if contract.get("x-tofu-contract").and_then(Value::as_str) != Some(CONTRACT_ID) {
        return Err(format!("{CONTRACT} is not {CONTRACT_ID}"));
    }
    Ok(contract)
}

/// Build the OpenAPI `components` object from the Rust schema registry.
pub fn components_value() -> Result<Value, String> {
    use tofu_api_contracts::openapi_components::COMPONENTS;
    let mut components = Object::new();
    for component in COMPONENTS {
        let category = components
            .entry(component.category.key().to_owned())
            .or_insert_with(|| Value::Object(Object::new()));
        let Some(category) = category.as_object_mut() else {
            return Err("OpenAPI component category is not an object".into());
        };
        let value: Value = serde_json::from_str(component.json).map_err(|error| {
            format!(
                "OpenAPI component {} {} is invalid JSON: {error}",
                component.category.key(),
                component.name
            )
        })?;
        category.insert(component.name.to_owned(), value);
    }
    Ok(Value::Object(components))
}

/// Assemble the sharded OpenAPI 3.1 paths source (`contracts/api_v1_paths/manifest.json`
/// -> `header.yaml` + ordered domain shards + `# TOFU_OPENAPI_COMPONENTS`),
/// rejecting orphaned shard files, duplicate shard names, or duplicate OpenAPI path keys.
pub fn load_paths_source(root: &std::path::Path) -> Result<String, String> {
    let manifest_path = root.join(PATHS_MANIFEST);
    let manifest_text = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("{PATHS_MANIFEST}: {error}"))?;
    let manifest: Value = serde_json::from_str(&manifest_text)
        .map_err(|error| format!("{PATHS_MANIFEST}: {error}"))?;
    let obj = object(&manifest, PATHS_MANIFEST)?;
    if string(field(obj, "contract", PATHS_MANIFEST)?, "contract")?
        != "tofu.api-v1-paths-manifest/v1"
    {
        return Err(format!(
            "{PATHS_MANIFEST}: contract must be tofu.api-v1-paths-manifest/v1"
        ));
    }
    let header_name = string(field(obj, "header", PATHS_MANIFEST)?, "header")?;
    let shards_arr = array(field(obj, "shards", PATHS_MANIFEST)?, "shards")?;
    if shards_arr.is_empty() {
        return Err(format!("{PATHS_MANIFEST}: shards must be non-empty"));
    }

    let paths_dir = root.join(PATHS_DIR);
    let mut listed = HashSet::new();
    let validate_rel_yaml = |name: &str| -> Result<(), String> {
        if !name.ends_with(".yaml")
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
        {
            return Err(format!("{PATHS_MANIFEST}: invalid shard filename {name:?}"));
        }
        Ok(())
    };
    validate_rel_yaml(header_name)?;
    listed.insert(header_name.to_owned());

    let mut shard_names = Vec::with_capacity(shards_arr.len());
    for entry in shards_arr {
        let name = string(entry, "shards[]")?;
        validate_rel_yaml(name)?;
        if !listed.insert(name.to_owned()) {
            return Err(format!("{PATHS_MANIFEST}: duplicate shard entry {name:?}"));
        }
        shard_names.push(name);
    }

    // Reject orphaned *.yaml shards under contracts/api_v1_paths/ not listed in manifest.json.
    for entry in std::fs::read_dir(&paths_dir).map_err(|error| format!("{PATHS_DIR}: {error}"))? {
        let entry = entry.map_err(|error| format!("{PATHS_DIR}: {error}"))?;
        let fname = entry.file_name();
        let Some(fname_str) = fname.to_str() else {
            continue;
        };
        if fname_str.ends_with(".yaml") && !listed.contains(fname_str) {
            return Err(format!(
                "{PATHS_DIR}/{fname_str}: unlisted shard file; add it to {PATHS_MANIFEST} or remove it"
            ));
        }
    }

    let mut combined = String::new();
    let header_text = std::fs::read_to_string(paths_dir.join(header_name))
        .map_err(|error| format!("{PATHS_DIR}/{header_name}: {error}"))?;
    combined.push_str(&header_text);
    if !combined.ends_with('\n') {
        combined.push('\n');
    }

    let mut seen_paths = HashSet::new();
    for shard in shard_names {
        let shard_text = std::fs::read_to_string(paths_dir.join(shard))
            .map_err(|error| format!("{PATHS_DIR}/{shard}: {error}"))?;
        for line in shard_text.lines() {
            if let Some(rest) = line.strip_prefix("  /") {
                if let Some(path_key) = rest.strip_suffix(':') {
                    let full = format!("/{path_key}");
                    if !seen_paths.insert(full.clone()) {
                        return Err(format!(
                            "{PATHS_DIR}/{shard}: duplicate OpenAPI path {full:?} across shards"
                        ));
                    }
                }
            }
        }
        combined.push_str(&shard_text);
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
    }
    combined.push_str("# TOFU_OPENAPI_COMPONENTS\n");
    Ok(combined)
}

/// Load the hand-authored paths document with components injected from the
/// Rust schema registry. Code generation never reads the generated YAML.
pub fn load_with_components(text: &str) -> Result<Value, String> {
    let mut contract: Value =
        serde_yaml::from_str(text).map_err(|error| format!("{PATHS_CONTRACT}: {error}"))?;
    if contract.get("x-tofu-contract").and_then(Value::as_str) != Some(CONTRACT_ID) {
        return Err(format!("{PATHS_CONTRACT} is not {CONTRACT_ID}"));
    }
    contract
        .as_object_mut()
        .ok_or_else(|| format!("{PATHS_CONTRACT} root is not an object"))?
        .insert("components".into(), components_value()?);
    Ok(contract)
}

/// Render the full generated OpenAPI document by replacing the component
/// marker in the hand-authored paths document.
pub fn render_yaml(paths_text: &str) -> Result<String, String> {
    const MARKER: &str = "# TOFU_OPENAPI_COMPONENTS";
    if paths_text.matches(MARKER).count() != 1 {
        return Err(format!(
            "{PATHS_CONTRACT} must contain exactly one {MARKER:?} marker"
        ));
    }
    let mut document = Object::new();
    document.insert("components".into(), components_value()?);
    let components = serde_yaml::to_string(&Value::Object(document))
        .map_err(|error| format!("{CONTRACT} components: {error}"))?
        .trim_start_matches("---\n")
        .trim_end()
        .to_owned();
    Ok(paths_text.replace(MARKER, &components))
}

fn unescape(token: &str) -> String {
    token.replace("~1", "/").replace("~0", "~")
}

/// Absent, null, or `"string"` JSON Schema `type`.
fn none_or_string(kind: Option<&Value>) -> bool {
    matches!(kind, None | Some(Value::Null)) || kind.and_then(Value::as_str) == Some("string")
}

fn all_strings(values: &Value) -> bool {
    values
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

fn description(schema: &Object) -> &str {
    schema
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// (item index, line index, field type) of one emitted struct field.
type FieldLine = (usize, usize, String);

struct Renderer<'c> {
    contract: &'c Value,
    items: Vec<Vec<String>>,
    pointer_names: HashMap<String, String>,
    used_names: HashSet<String>,
    component_names: HashMap<String, String>,
    /// Direct (non-indirected) struct field edges, for Box on cycles.
    direct_edges: HashMap<String, HashSet<String>>,
    /// (struct, its fields) in emission order.
    struct_fields: Vec<(String, Vec<FieldLine>)>,
}

impl<'c> Renderer<'c> {
    fn new(contract: &'c Value) -> Self {
        let mut renderer = Renderer {
            contract,
            items: Vec::new(),
            pointer_names: HashMap::new(),
            used_names: HashSet::new(),
            component_names: HashMap::new(),
            direct_edges: HashMap::new(),
            struct_fields: Vec::new(),
        };
        if let Some(schemas) = component_schemas(contract) {
            for name in schemas.keys() {
                let claimed = renderer.claim(&rust_type_name(name));
                renderer.component_names.insert(name.clone(), claimed);
            }
        }
        renderer
    }

    fn claim(&mut self, name: &str) -> String {
        let mut candidate = name.to_string();
        let mut suffix = 2;
        while self.used_names.contains(&candidate) {
            candidate = format!("{name}{suffix}");
            suffix += 1;
        }
        self.used_names.insert(candidate.clone());
        candidate
    }

    fn resolve(&self, pointer: &str) -> Result<&'c Value, String> {
        let Some(path) = pointer.strip_prefix("#/") else {
            return Err(format!("non-local reference in contract: {pointer:?}"));
        };
        let mut target = self.contract;
        for token in path.split('/') {
            target = target
                .as_object()
                .and_then(|map| map.get(&unescape(token)))
                .ok_or_else(|| format!("unresolvable reference in contract: {pointer:?}"))?;
        }
        Ok(target)
    }

    // ── schema → type expression ──────────────────────────────────────
    fn ref_type(&mut self, pointer: &str, hint: &str) -> Result<String, String> {
        if let Some(name) = pointer.strip_prefix("#/components/schemas/") {
            let name = unescape(name);
            return self
                .component_names
                .get(&name)
                .cloned()
                .ok_or_else(|| format!("reference to unknown component schema {name:?}"));
        }
        if let Some(name) = self.pointer_names.get(pointer) {
            return Ok(name.clone());
        }
        let last = pointer.rsplit('/').next().unwrap_or(pointer);
        let name = self.claim(&format!("{hint}{}", rust_type_name(&unescape(last))));
        self.pointer_names.insert(pointer.to_string(), name.clone());
        let target = self.resolve(pointer)?;
        self.named_item(&name, target, &format!("Schema at `{pointer}`."))?;
        Ok(name)
    }

    /// (non-null schema, true) when `schema` is `T | null`, else (schema, false).
    fn nullable_inner(schema: &Value) -> (Cow<'_, Value>, bool) {
        let Some(map) = schema.as_object() else {
            return (Cow::Borrowed(schema), false);
        };
        if let Some(Value::Array(kinds)) = map.get("type") {
            if kinds.iter().any(|kind| kind == "null") {
                let rest: Vec<Value> = kinds
                    .iter()
                    .filter(|kind| *kind != "null")
                    .cloned()
                    .collect();
                if rest.is_empty() {
                    return (Cow::Owned(json!({})), true);
                }
                let mut replaced = map.clone();
                let kind = if rest.len() == 1 {
                    rest.into_iter().next().expect("one kind")
                } else {
                    Value::Array(rest)
                };
                replaced.insert("type".to_string(), kind);
                return (Cow::Owned(Value::Object(replaced)), true);
            }
        }
        let null = json!({"type": "null"});
        for key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(options)) = map.get(key) {
                let rest: Vec<&Value> = options.iter().filter(|item| **item != null).collect();
                if rest.len() == 1 && options.len() == 2 {
                    if let Some(reference) = rest[0].get("$ref") {
                        return (Cow::Owned(json!({"$ref": reference})), true);
                    }
                    let mut merged: Object = map
                        .iter()
                        .filter(|(name, _)| name.as_str() != key)
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect();
                    if let Some(option) = rest[0].as_object() {
                        for (name, value) in option {
                            merged.insert(name.clone(), value.clone());
                        }
                    }
                    return (Cow::Owned(Value::Object(merged)), true);
                }
            }
        }
        (Cow::Borrowed(schema), false)
    }

    /// (Rust type of the non-null shape, nullable).
    fn type_of(&mut self, schema: &Value, hint: &str) -> Result<(String, bool), String> {
        if !schema.is_object() {
            return Ok((VALUE.to_string(), false));
        }
        let (schema, nullable) = Self::nullable_inner(schema);
        let map = schema.as_object().expect("nullable_inner keeps objects");
        if let Some(reference) = map.get("$ref") {
            let reference = string(reference, "$ref")?;
            return Ok((self.ref_type(reference, hint)?, nullable));
        }
        if map.contains_key("oneOf") || map.contains_key("anyOf") {
            return Ok((VALUE.to_string(), false));
        }
        if let Some(options) = map.get("allOf") {
            let options = array(options, "allOf")?;
            if options.len() == 1 && map.len() == 1 {
                return self.type_of(&options[0], hint);
            }
            return Ok((VALUE.to_string(), false));
        }
        let kind = map.get("type");
        if none_or_string(kind) && map.get("const").is_some_and(Value::is_string) {
            return Ok(("String".to_string(), nullable));
        }
        if kind.is_some_and(Value::is_array) {
            return Ok((VALUE.to_string(), false));
        }
        if none_or_string(kind) {
            if let Some(values) = map.get("enum") {
                if truthy(values) && all_strings(values) {
                    let name = self.claim(hint);
                    self.emit_enum(&name, map, "")?;
                    return Ok((name, nullable));
                }
                return Ok((VALUE.to_string(), false));
            }
        }
        let primitive = match kind.and_then(Value::as_str) {
            Some("string") => Some("String"),
            Some("integer") => Some("i64"),
            Some("number") => Some("serde_json::Number"),
            Some("boolean") => Some("bool"),
            _ => None,
        };
        if let Some(primitive) = primitive {
            return Ok((primitive.to_string(), nullable));
        }
        match kind.and_then(Value::as_str) {
            Some("null") => return Ok((VALUE.to_string(), false)),
            Some("array") => {
                let empty = json!({});
                let items = map.get("items").unwrap_or(&empty);
                let (mut item_type, item_nullable) = self.type_of(items, &format!("{hint}Item"))?;
                if item_nullable {
                    item_type = format!("Option<{item_type}>");
                }
                return Ok((format!("Vec<{item_type}>"), nullable));
            }
            _ => {}
        }
        if kind.and_then(Value::as_str) == Some("object") || map.contains_key("properties") {
            if map.get("properties").is_some_and(truthy) {
                let name = self.claim(hint);
                self.emit_struct(&name, map, "")?;
                return Ok((name, nullable));
            }
            let open = Value::Bool(true);
            let extra = map.get("additionalProperties").unwrap_or(&open);
            let is_empty_object = extra.as_object().is_some_and(Object::is_empty);
            if extra == &Value::Bool(true) || is_empty_object || extra == &Value::Bool(false) {
                return Ok((
                    "serde_json::Map<String, serde_json::Value>".to_string(),
                    nullable,
                ));
            }
            let (mut value_type, value_nullable) = self.type_of(extra, &format!("{hint}Value"))?;
            if value_nullable {
                value_type = format!("Option<{value_type}>");
            }
            return Ok((
                format!("std::collections::BTreeMap<String, {value_type}>"),
                nullable,
            ));
        }
        Ok((VALUE.to_string(), false))
    }

    // ── named items ──────────────────────────────────────────────────
    fn named_item(&mut self, name: &str, schema: &Value, doc: &str) -> Result<(), String> {
        if schema.is_object() {
            let (inner, nullable) = Self::nullable_inner(schema);
            let inner = inner.as_object().expect("nullable_inner keeps objects");
            if !inner.contains_key("$ref") && !nullable {
                let kind = inner.get("type");
                let doc = if doc.is_empty() {
                    description(inner)
                } else {
                    doc
                };
                if (kind.and_then(Value::as_str) == Some("object")
                    || inner.contains_key("properties"))
                    && inner.get("properties").is_some_and(truthy)
                    && !["oneOf", "anyOf", "allOf"]
                        .iter()
                        .any(|key| inner.contains_key(*key))
                {
                    return self.emit_struct(name, inner, doc);
                }
                if let Some(values) = inner.get("enum") {
                    if none_or_string(kind)
                        && truthy(values)
                        && !inner.contains_key("const")
                        && all_strings(values)
                    {
                        return self.emit_enum(name, inner, doc);
                    }
                }
            }
        }
        let (mut rust_type, nullable) = self.type_of(schema, &format!("{name}Inner"))?;
        if nullable {
            rust_type = format!("Option<{rust_type}>");
        }
        let mut lines = Vec::new();
        if !doc.is_empty() {
            lines.push(format!("/// {}", doc_text(doc)));
        }
        lines.push(format!("pub type {name} = {rust_type};"));
        self.items.push(lines);
        Ok(())
    }

    fn emit_enum(&mut self, name: &str, schema: &Object, doc: &str) -> Result<(), String> {
        let doc = if doc.is_empty() {
            description(schema)
        } else {
            doc
        };
        let mut lines = Vec::new();
        if !doc.is_empty() {
            lines.push(format!("/// {}", doc_text(doc)));
        }
        lines.push(
            "#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]".into(),
        );
        lines.push(format!("pub enum {name} {{"));
        let mut seen = HashSet::new();
        for value in array(field(schema, "enum", name)?, name)? {
            let Some(value) = value.as_str() else {
                continue;
            };
            let base = rust_type_name(value);
            let mut variant = base.clone();
            let mut suffix = 2;
            while seen.contains(&variant) {
                variant = format!("{base}{suffix}");
                suffix += 1;
            }
            seen.insert(variant.clone());
            lines.push(format!("    #[serde(rename = {})]", rust_string(value)));
            lines.push(format!("    {variant},"));
        }
        lines.push("}".into());
        self.items.push(lines);
        Ok(())
    }

    fn emit_struct(&mut self, name: &str, schema: &Object, doc: &str) -> Result<(), String> {
        let doc = if doc.is_empty() {
            description(schema)
        } else {
            doc
        };
        let properties = object(field(schema, "properties", name)?, name)?;
        let required: HashSet<&str> = match schema.get("required") {
            Some(values) => array(values, name)?
                .iter()
                .filter_map(Value::as_str)
                .collect(),
            None => HashSet::new(),
        };
        let closed = schema.get("additionalProperties") == Some(&Value::Bool(false));
        let mut lines = Vec::new();
        if !doc.is_empty() {
            lines.push(format!("/// {}", doc_text(doc)));
        }
        lines.push("#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]".into());
        if closed {
            lines.push("#[serde(deny_unknown_fields)]".into());
        }
        lines.push(format!("pub struct {name} {{"));
        let index = self.items.len();
        self.items.push(lines); // reserve order; fields appended below
        let exact: HashSet<&str> = properties
            .keys()
            .filter(|wire| rust_field_name(wire) == **wire)
            .map(String::as_str)
            .collect();
        let mut seen: HashSet<String> = HashSet::new();
        if !closed {
            seen.insert("extra".into());
        }
        self.direct_edges.entry(name.to_string()).or_default();
        let fields_index = self.struct_fields.len();
        self.struct_fields.push((name.to_string(), Vec::new()));
        for (wire, property) in properties {
            let mut ident = rust_field_name(wire);
            if ident != *wire && exact.contains(ident.as_str()) {
                ident = rust_field_name(&wire.to_lowercase());
            }
            let base = ident.clone();
            let mut suffix = 2;
            while seen.contains(&ident) {
                ident = format!("{base}_{suffix}");
                suffix += 1;
            }
            seen.insert(ident.clone());
            let (value_type, nullable) =
                self.type_of(property, &format!("{name}{}", rust_type_name(wire)))?;
            let property_description = property
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let lines = &mut self.items[index];
            if !property_description.is_empty() {
                lines.push(format!("    /// {}", doc_text(property_description)));
            }
            let mut attributes = vec![format!("rename = {}", rust_string(wire))];
            let rust_type;
            if required.contains(wire.as_str()) {
                rust_type = if nullable {
                    format!("Option<{value_type}>")
                } else {
                    value_type.clone()
                };
                if value_type == VALUE && !nullable {
                    attributes.push("default".into());
                }
            } else if nullable || value_type == VALUE {
                let inner = if nullable {
                    format!("Option<{value_type}>")
                } else {
                    value_type.clone()
                };
                rust_type = format!("Option<{inner}>");
                attributes.extend([
                    "default".to_string(),
                    "deserialize_with = \"crate::wire::present\"".to_string(),
                    "skip_serializing_if = \"Option::is_none\"".to_string(),
                ]);
            } else {
                rust_type = format!("Option<{value_type}>");
                attributes.extend([
                    "default".to_string(),
                    "skip_serializing_if = \"Option::is_none\"".to_string(),
                ]);
            }
            lines.push(format!("    #[serde({})]", attributes.join(", ")));
            let line_index = lines.len();
            lines.push(format!("    pub {ident}: {rust_type},"));
            if self.used_names.contains(&value_type) {
                self.direct_edges
                    .get_mut(name)
                    .expect("edges registered")
                    .insert(value_type.clone());
            }
            self.struct_fields[fields_index]
                .1
                .push((index, line_index, value_type));
        }
        let lines = &mut self.items[index];
        if !closed {
            lines.push(
                "    /// Properties the schema does not name; kept for lossless round trips."
                    .into(),
            );
            lines.push("    #[serde(flatten)]".into());
            lines.push("    pub extra: serde_json::Map<String, serde_json::Value>,".into());
        }
        lines.push("}".into());
        Ok(())
    }

    fn reaches(&self, start: &str, goal: &str) -> bool {
        let mut stack = vec![start.to_string()];
        let mut seen = HashSet::new();
        while let Some(node) = stack.pop() {
            if node == goal {
                return true;
            }
            if !seen.insert(node.clone()) {
                continue;
            }
            if let Some(edges) = self.direct_edges.get(&node) {
                stack.extend(edges.iter().cloned());
            }
        }
        false
    }

    fn box_cycles(&mut self) {
        let mut replacements = Vec::new();
        for (name, fields) in &self.struct_fields {
            for (item_index, line_index, value_type) in fields {
                if self.direct_edges.contains_key(value_type) && self.reaches(value_type, name) {
                    replacements.push((*item_index, *line_index, value_type.clone()));
                }
            }
        }
        for (item_index, line_index, value_type) in replacements {
            // The field is `T`, `Option<T>` or `Option<Option<T>>`: box T once.
            let line = &mut self.items[item_index][line_index];
            for (from, to) in [
                (format!(": {value_type},"), format!(": Box<{value_type}>,")),
                (format!("<{value_type}>,"), format!("<Box<{value_type}>>,")),
                (
                    format!("<{value_type}>>,"),
                    format!("<Box<{value_type}>>>,"),
                ),
            ] {
                if line.ends_with(&from) {
                    *line = format!("{}{to}", &line[..line.len() - from.len()]);
                    break;
                }
            }
        }
    }
}

fn component_schemas(contract: &Value) -> Option<&Object> {
    contract.get("components")?.get("schemas")?.as_object()
}

/// OpenAPI path, lower-case method and operation for every published path.
struct OperationRow<'c> {
    path: &'c str,
    method: String,
    operation: &'c Object,
}

fn operation_rows(contract: &Value) -> Result<Vec<OperationRow<'_>>, String> {
    let mut rows = Vec::new();
    for (path, item) in object(
        field(object(contract, CONTRACT)?, "paths", CONTRACT)?,
        "paths",
    )? {
        for (method, operation) in object(item, path)? {
            if !METHODS.contains(&method.as_str()) {
                continue;
            }
            rows.push(OperationRow {
                path,
                method: method.clone(),
                operation: object(operation, path)?,
            });
        }
    }
    Ok(rows)
}

/// Registered rules use native `<parameter>` captures, never OpenAPI `{...}`.
pub fn validate_route_rules(routes: &[RouteRegistration]) -> Result<(), String> {
    for route in routes {
        if route.rule.contains(['{', '}']) {
            return Err(format!(
                "{} {}: rule must use <parameter> for native path captures (found {:?})",
                route.method, route.rule, route.rule
            ));
        }
    }
    Ok(())
}

fn is_bare_ref(schema: &Value) -> bool {
    schema
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.contains_key("$ref"))
}

fn optional_rust_string(value: Option<&str>) -> String {
    value
        .map(|value| format!("Some({})", rust_string(value)))
        .unwrap_or_else(|| "None".to_owned())
}

fn optional_rust_bool(value: Option<bool>) -> String {
    value
        .map(|value| format!("Some({value})"))
        .unwrap_or_else(|| "None".to_owned())
}

fn rust_scopes(value: Option<&[&str]>) -> String {
    value
        .map(|values| {
            let literals: Vec<String> = values.iter().map(|value| rust_string(value)).collect();
            format!("Some(&[{}])", literals.join(", "))
        })
        .unwrap_or_else(|| "None".to_owned())
}

pub fn render_rust(contract: &Value, routes: &[RouteRegistration]) -> Result<String, String> {
    validate_route_rules(routes)?;
    let mut renderer = Renderer::new(contract);
    if let Some(schemas) = component_schemas(contract) {
        for (name, schema) in schemas {
            let claimed = renderer.component_names[name].clone();
            let doc = schema.as_object().map(description).unwrap_or("");
            renderer.named_item(&claimed, schema, doc)?;
        }
    }
    let rows = operation_rows(contract)?;
    for row in &rows {
        let path = row.path;
        let operation = row.operation;
        let method = row.method.to_uppercase();
        let operation_id = string(field(operation, "operationId", path)?, path)?;
        if !EMITTED_INLINE_OPERATIONS.contains(&operation_id) {
            continue;
        }
        let op_name = renderer.claim(&rust_type_name(operation_id));
        let mut properties = Object::new();
        let mut required = Vec::new();
        if let Some(parameters) = operation.get("parameters") {
            for parameter in array(parameters, path)? {
                let Some(parameter) = parameter.as_object() else {
                    continue;
                };
                let location = parameter.get("in").and_then(Value::as_str);
                if !matches!(location, Some("path" | "query")) {
                    continue;
                }
                let name = string(field(parameter, "name", path)?, path)?;
                if properties.contains_key(name) {
                    continue;
                }
                properties.insert(
                    name.to_string(),
                    parameter
                        .get("schema")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                );
                if parameter.get("required").is_some_and(truthy) {
                    required.push(Value::String(name.to_string()));
                }
            }
        }
        if !properties.is_empty() {
            let name = renderer.claim(&format!("{op_name}Params"));
            let schema = json!({
                "type": "object", "properties": properties, "required": required,
                "additionalProperties": false,
            });
            renderer.emit_struct(
                &name,
                schema.as_object().expect("object"),
                &format!("Path and query parameters of `{method} {path}`."),
            )?;
        }
        let mut body = operation.get("requestBody");
        if let Some(reference) = body.and_then(|body| body.get("$ref")) {
            body = Some(renderer.resolve(string(reference, "$ref")?)?);
        }
        if let Some(body) = body.filter(|body| truthy(body)) {
            for media in JSON_MEDIA {
                let schema = body
                    .get("content")
                    .and_then(|content| content.get(*media))
                    .and_then(|media| media.get("schema"))
                    .filter(|schema| !schema.is_null());
                if let Some(schema) = schema {
                    let name = renderer.claim(&format!("{op_name}Request"));
                    renderer.named_item(
                        &name,
                        schema,
                        &format!("JSON request body of `{method} {path}`."),
                    )?;
                    break;
                }
            }
        }
        if let Some(responses) = operation.get("responses") {
            for (status, response) in object(responses, path)? {
                if response.get("$ref").is_some() {
                    continue;
                }
                for media in JSON_MEDIA {
                    let schema = response
                        .get("content")
                        .and_then(|content| content.get(*media))
                        .and_then(|media| media.get("schema"))
                        .filter(|schema| !schema.is_null());
                    if let Some(schema) = schema {
                        if is_bare_ref(schema) {
                            break;
                        }
                        let name =
                            renderer.claim(&format!("{op_name}Response{}", rust_type_name(status)));
                        renderer.named_item(
                            &name,
                            schema,
                            &format!("`{status}` JSON response of `{method} {path}`."),
                        )?;
                        break;
                    }
                }
            }
        }
    }
    renderer.box_cycles();

    let contract_map = object(contract, CONTRACT)?;
    let mut lines: Vec<String> = [
        "//! @generated by tofu-xtask contracts (packages/tofu-xtask) from",
        "//! packages/tofu-api-contracts/src/route_registry.rs and contracts/api_v1.yaml; do not edit.",
        "//!",
        "//! Operation metadata comes from the route registry; serde types come from",
        "//! the published component schemas and explicitly exported operation bodies.",
        "//! Mapping rules: packages/tofu-xtask/src/api_v1.rs.",
        "",
        "#![allow(clippy::large_enum_variant, clippy::enum_variant_names)]",
        "",
        "use serde::{Deserialize, Serialize};",
        "",
    ]
    .map(String::from)
    .to_vec();
    lines.push(format!(
        "pub const CONTRACT_ID: &str = {};",
        rust_string(string(
            field(contract_map, "x-tofu-contract", CONTRACT)?,
            CONTRACT
        )?)
    ));
    lines.push(format!(
        "pub const API_MAJOR: u32 = {};",
        integer(
            field(contract_map, "x-tofu-api-major", CONTRACT)?,
            "x-tofu-api-major"
        )?
    ));
    lines.push(format!(
        "pub const OPENAPI_VERSION: &str = {};",
        rust_string(string(field(contract_map, "openapi", CONTRACT)?, CONTRACT)?)
    ));
    lines.extend(
        [
            "",
            "#[derive(Clone, Copy, Debug, Eq, PartialEq)]",
            "pub enum Transport {",
            "    Http,",
            "    Websocket,",
            "}",
            "",
            "#[derive(Clone, Copy, Debug, Eq, PartialEq)]",
            "pub struct Operation {",
            "    pub method: &'static str,",
            "    /// OpenAPI path; `None` for registered routes outside the published surface.",
            "    pub path: Option<&'static str>,",
            "    /// Route rule of the serving handler (`<parameter>` path captures).",
            "    pub rule: &'static str,",
            "    pub operation_id: Option<&'static str>,",
            "    pub transport: Transport,",
            "    pub response_contract: Option<&'static str>,",
            "    pub raw_success: bool,",
            "    pub scope: Option<&'static str>,",
            "    pub public: Option<bool>,",
            "    pub required_scopes: Option<&'static [&'static str]>,",
            "    /// Bridge endpoints authenticate with `X-Bridge-Secret`, never peer address.",
            "    pub bridge: bool,",
            "    pub documented: bool,",
            "    pub owner: &'static str,",
            "    pub handler: &'static str,",
            "}",
            "",
            "/// Every registered operation, sorted by (rule, method, transport).",
            "pub static OPERATIONS: &[Operation] = &[",
        ]
        .map(String::from),
    );
    let mut ordered_routes: Vec<&RouteRegistration> = routes.iter().collect();
    ordered_routes.sort_by_key(|route| {
        (
            route.rule,
            route.method,
            match route.transport {
                tofu_api_contracts::generated_api_v1::Transport::Http => "http",
                tofu_api_contracts::generated_api_v1::Transport::Websocket => "websocket",
            },
        )
    });
    for route in ordered_routes {
        lines.extend([
            "    Operation {".to_string(),
            format!("        method: {},", rust_string(route.method)),
            format!("        path: {},", optional_rust_string(route.path)),
            format!("        rule: {},", rust_string(route.rule)),
            format!(
                "        operation_id: {},",
                optional_rust_string(route.operation_id)
            ),
            format!(
                "        transport: Transport::{},",
                match route.transport {
                    tofu_api_contracts::generated_api_v1::Transport::Http => "Http",
                    tofu_api_contracts::generated_api_v1::Transport::Websocket => "Websocket",
                }
            ),
            format!(
                "        response_contract: {},",
                optional_rust_string(route.response_contract)
            ),
            format!("        raw_success: {},", route.raw_success),
            format!("        scope: {},", optional_rust_string(route.scope)),
            format!("        public: {},", optional_rust_bool(route.public)),
            format!(
                "        required_scopes: {},",
                rust_scopes(route.required_scopes)
            ),
            format!("        bridge: {},", route.bridge),
            format!("        documented: {},", route.documented),
            format!("        owner: {},", rust_string(route.owner)),
            format!("        handler: {},", rust_string(route.handler)),
            "    },".to_string(),
        ]);
    }
    lines.extend(
        [
            "];",
            "",
            "pub fn operation(method: &str, rule: &str) -> Option<&'static Operation> {",
            "    OPERATIONS",
            "        .iter()",
            "        .find(|operation| operation.method == method && operation.rule == rule)",
            "}",
            "",
        ]
        .map(String::from),
    );
    for item in renderer.items {
        lines.extend(item);
        lines.push(String::new());
    }
    Ok(lines.join("\n"))
}

/// The endpoint index: every route record as `{method, path: rule, ...}`,
/// sorted by (path, method, transport). `owner` is the primary native Rust
/// module and `nativeOwner` lists every relevant Rust module.
pub fn render_index(contract: &Value, routes: &[RouteRegistration]) -> Result<String, String> {
    let mut endpoints = Vec::new();
    let mut ordered: Vec<&RouteRegistration> = routes.iter().collect();
    ordered.sort_by_key(|route| {
        (
            route.rule,
            route.method,
            match route.transport {
                tofu_api_contracts::generated_api_v1::Transport::Http => "http",
                tofu_api_contracts::generated_api_v1::Transport::Websocket => "websocket",
            },
        )
    });
    for route in ordered {
        let transport = match route.transport {
            tofu_api_contracts::generated_api_v1::Transport::Http => "http",
            tofu_api_contracts::generated_api_v1::Transport::Websocket => "websocket",
        };
        let mut entry = Object::new();
        entry.insert("method".into(), Value::String(route.method.to_owned()));
        entry.insert("path".into(), Value::String(route.rule.to_owned()));
        entry.insert("transport".into(), Value::String(transport.to_owned()));
        entry.insert(
            "responseContract".into(),
            route
                .response_contract
                .map(|value| Value::String(value.to_owned()))
                .unwrap_or(Value::Null),
        );
        if route.raw_success {
            entry.insert("rawSuccess".into(), Value::Bool(true));
        }
        entry.insert("summary".into(), Value::String(route.summary.to_owned()));
        entry.insert(
            "tags".into(),
            Value::Array(
                route
                    .tags
                    .iter()
                    .map(|tag| Value::String((*tag).to_owned()))
                    .collect(),
            ),
        );
        entry.insert(
            "scope".into(),
            route
                .scope
                .map(|value| Value::String(value.to_owned()))
                .unwrap_or(Value::Null),
        );
        entry.insert(
            "public".into(),
            route.public.map(Value::Bool).unwrap_or(Value::Null),
        );
        entry.insert(
            "requiredScopes".into(),
            route
                .required_scopes
                .map(|scopes| {
                    Value::Array(
                        scopes
                            .iter()
                            .map(|scope| Value::String((*scope).to_owned()))
                            .collect(),
                    )
                })
                .unwrap_or(Value::Null),
        );
        entry.insert("documented".into(), Value::Bool(route.documented));
        entry.insert("owner".into(), Value::String(route.owner.to_owned()));
        entry.insert("handler".into(), Value::String(route.handler.to_owned()));
        entry.insert(
            "nativeOwner".into(),
            Value::Array(
                route
                    .native_owner
                    .iter()
                    .map(|owner| Value::String((*owner).to_owned()))
                    .collect(),
            ),
        );
        endpoints.push(entry);
    }
    let contract_map = object(contract, CONTRACT)?;
    let mut document = Object::new();
    document.insert("$comment".into(), Value::String(INDEX_COMMENT.into()));
    document.insert(
        "contract".into(),
        Value::String("tofu.api-endpoint-index/v1".into()),
    );
    document.insert(
        "apiMajor".into(),
        field(contract_map, "x-tofu-api-major", CONTRACT)?.clone(),
    );
    document.insert(
        "scope".into(),
        field(contract_map, "x-tofu-scope", CONTRACT)?.clone(),
    );
    document.insert(
        "endpoints".into(),
        Value::Array(endpoints.into_iter().map(Value::Object).collect()),
    );
    document.insert("unresolved".into(), Value::Array(Vec::new()));
    let text = serde_json::to_string_pretty(&Value::Object(document))
        .map_err(|error| format!("{INDEX_OUTPUT}: {error}"))?;
    Ok(text + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contract(schemas: Value) -> Value {
        json!({
            "openapi": "3.1.0", "x-tofu-contract": CONTRACT_ID, "x-tofu-api-major": 4,
            "x-tofu-scope": "test", "paths": {}, "components": {"schemas": schemas},
        })
    }

    fn test_routes() -> Vec<RouteRegistration> {
        vec![
            RouteRegistration {
                method: "GET",
                path: Some("/api/v4/example/{id}"),
                rule: "/api/v4/example/<id>",
                operation_id: Some("getExample"),
                transport: tofu_api_contracts::generated_api_v1::Transport::Http,
                response_contract: None,
                raw_success: false,
                summary: "",
                tags: &[],
                scope: None,
                public: None,
                required_scopes: None,
                bridge: false,
                documented: true,
                owner: "packages/tofu-front-rs/host/src/routes/example.rs",
                handler: "example::get",
                native_owner: &["packages/tofu-front-rs/host/src/routes/example.rs"],
            },
            RouteRegistration {
                method: "GET",
                path: Some("/api/v4/trading/market/history"),
                rule: "/api/v4/trading/market/history",
                operation_id: Some("getTradingProviderMarketHistory"),
                transport: tofu_api_contracts::generated_api_v1::Transport::Http,
                response_contract: None,
                raw_success: false,
                summary: "",
                tags: &[],
                scope: None,
                public: None,
                required_scopes: None,
                bridge: false,
                documented: true,
                owner: "packages/tofu-front-rs/host/src/routes/trading.rs",
                handler: "trading::history",
                native_owner: &["packages/tofu-front-rs/host/src/routes/trading.rs"],
            },
        ]
    }

    fn render_rust(contract: &Value) -> Result<String, String> {
        let routes = test_routes();
        super::render_rust(contract, &routes)
    }

    fn field_line(rendered: &str, name: &str) -> String {
        rendered
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("pub {name}:")))
            .unwrap_or_else(|| panic!("no field {name}"))
            .trim()
            .to_string()
    }

    #[test]
    fn native_route_rules_reject_openapi_parameter_spelling() {
        let route = test_routes()[0];
        let problem = validate_route_rules(&[RouteRegistration {
            rule: "/api/v4/example/{id}",
            ..route
        }])
        .unwrap_err();
        assert!(problem.contains("GET /api/v4/example/{id}"), "{problem}");
        assert!(problem.contains("<parameter>"), "{problem}");
        let index = render_index(&contract(json!({})), &test_routes()).unwrap();
        assert!(index.contains("/api/v4/example/<id>"));
        assert!(index.contains("packages/tofu-front-rs/host/src/routes/example.rs"));
        assert!(!index.contains("legacyOwner"));
    }

    #[test]
    fn committed_api_yaml_is_rendered_from_paths_and_components() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let paths = load_paths_source(&root).expect("api paths shards");
        let generated = render_yaml(&paths).expect("render api yaml");
        let committed = std::fs::read_to_string(root.join(CONTRACT)).expect("generated api yaml");
        assert_eq!(committed, generated);
    }

    #[test]
    fn sharded_paths_loader_rejects_orphan_shards_and_duplicate_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths_dir = dir.path().join(PATHS_DIR);
        std::fs::create_dir_all(&paths_dir).unwrap();
        std::fs::write(
            paths_dir.join("header.yaml"),
            "openapi: 3.1.0\nx-tofu-contract: tofu.api-contract/v1\npaths:\n",
        )
        .unwrap();
        std::fs::write(
            paths_dir.join("a.yaml"),
            "  /api/v4/demo:\n    get:\n      responses: {}\n",
        )
        .unwrap();
        std::fs::write(
            paths_dir.join("b.yaml"),
            "  /api/v4/demo:\n    post:\n      responses: {}\n",
        )
        .unwrap();
        std::fs::write(
            paths_dir.join("manifest.json"),
            r#"{"contract":"tofu.api-v1-paths-manifest/v1","header":"header.yaml","shards":["a.yaml"]}"#,
        )
        .unwrap();
        let orphan_err = load_paths_source(dir.path()).unwrap_err();
        assert!(orphan_err.contains("unlisted shard file"), "{orphan_err}");

        std::fs::write(
            paths_dir.join("manifest.json"),
            r#"{"contract":"tofu.api-v1-paths-manifest/v1","header":"header.yaml","shards":["a.yaml","b.yaml"]}"#,
        )
        .unwrap();
        let dup_err = load_paths_source(dir.path()).unwrap_err();
        assert!(dup_err.contains("duplicate OpenAPI path"), "{dup_err}");
    }

    #[test]
    fn committed_yaml_matches_the_route_registry() {
        use std::collections::BTreeSet;
        use tofu_api_contracts::route_registry::ROUTES;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let text = std::fs::read_to_string(root.join("contracts/api_v1.yaml")).unwrap();
        let contract = load(&text).unwrap();
        let rows = operation_rows(&contract).unwrap();
        let published: Vec<_> = ROUTES.iter().filter(|route| route.path.is_some()).collect();
        assert_eq!(rows.len(), published.len(), "published route count");
        let mut seen = BTreeSet::new();
        for row in &rows {
            let method = row.method.to_uppercase();
            let route = published
                .iter()
                .find(|route| {
                    route.method.eq_ignore_ascii_case(&method) && route.path == Some(row.path)
                })
                .unwrap_or_else(|| {
                    panic!("{method} {} is missing from route_registry.rs", row.path)
                });
            assert!(
                seen.insert((method.clone(), row.path)),
                "duplicate YAML operation {method} {}",
                row.path
            );
            assert_eq!(
                route.operation_id,
                row.operation.get("operationId").and_then(Value::as_str),
                "{method} {} operationId",
                row.path
            );
            assert_eq!(
                route.summary,
                row.operation
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "{method} {} summary",
                row.path
            );
            let tags: Vec<&str> = row
                .operation
                .get("tags")
                .and_then(Value::as_array)
                .map(|values| values.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            assert_eq!(route.tags.to_vec(), tags, "{method} {} tags", row.path);
        }
        for route in published {
            let method = route.method.to_uppercase();
            assert!(
                seen.contains(&(method.clone(), route.path.unwrap())),
                "{method} {:?} is missing from api_v1.yaml",
                route.path
            );
        }
    }

    #[test]
    fn a_recursive_field_is_boxed_exactly_once() {
        let rendered = render_rust(&contract(json!({"Node": {
            "type": "object",
            "properties": {
                "child": {"$ref": "#/components/schemas/Node"},
                "next": {"$ref": "#/components/schemas/Node"},
                "maybe": {"anyOf": [{"$ref": "#/components/schemas/Node"}, {"type": "null"}]},
                "kids": {"type": "array", "items": {"$ref": "#/components/schemas/Node"}},
            },
            "required": ["child"],
        }})))
        .unwrap();
        assert_eq!(field_line(&rendered, "child"), "pub child: Box<Node>,");
        assert_eq!(
            field_line(&rendered, "next"),
            "pub next: Option<Box<Node>>,"
        );
        assert_eq!(
            field_line(&rendered, "maybe"),
            "pub maybe: Option<Option<Box<Node>>>,"
        );
        assert_eq!(
            field_line(&rendered, "kids"),
            "pub kids: Option<Vec<Node>>,"
        );
    }

    #[test]
    fn absent_and_null_stay_distinct_and_open_objects_keep_extra() {
        let rendered = render_rust(&contract(json!({"Item": {
            "type": "object",
            "properties": {"note": {"type": ["string", "null"]}, "id": {"type": "integer"}},
            "required": ["id"],
        }})))
        .unwrap();
        assert_eq!(
            field_line(&rendered, "note"),
            "pub note: Option<Option<String>>,"
        );
        assert_eq!(field_line(&rendered, "id"), "pub id: i64,");
        assert!(rendered.contains("pub extra: serde_json::Map<String, serde_json::Value>,"));
    }

    #[test]
    fn inline_operation_dtos_are_emitted_only_for_allowlisted_operations() {
        let mut document = contract(json!({
            "Problem": {
                "type": "object",
                "additionalProperties": false,
                "properties": {"status": {"type": "integer"}},
                "required": ["status"],
            }
        }));
        document["paths"] = json!({
            "/api/v4/example/{id}": {
                "get": {
                    "operationId": "getExample",
                    "parameters": [
                        {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}
                    ],
                    "responses": {
                        "200": {"content": {"application/json": {"schema": {
                            "type": "object",
                            "properties": {"ok": {"type": "boolean"}},
                            "required": ["ok"],
                        }}}},
                        "400": {"content": {"application/problem+json": {"schema": {
                            "$ref": "#/components/schemas/Problem"
                        }}}}
                    }
                }
            },
            "/api/v4/trading/market/history": {
                "get": {
                    "operationId": "getTradingProviderMarketHistory",
                    "parameters": [
                        {"name": "code", "in": "query", "required": true, "schema": {"type": "string"}}
                    ],
                    "responses": {
                        "200": {"content": {"application/json": {"schema": {
                            "type": "object",
                            "properties": {"ok": {"type": "boolean"}},
                            "required": ["ok"],
                        }}}},
                        "400": {"content": {"application/problem+json": {"schema": {
                            "$ref": "#/components/schemas/Problem"
                        }}}}
                    }
                }
            }
        });
        let rendered = render_rust(&document).unwrap();
        // Both operations appear in OPERATIONS and Problem is emitted from components.schemas.
        assert!(rendered.contains("operation_id: Some(\"getExample\")"));
        assert!(rendered.contains("operation_id: Some(\"getTradingProviderMarketHistory\")"));
        assert!(rendered.contains("pub struct Problem {"));
        // Unlisted operations do not generate inline DTOs or Problem aliases.
        assert!(!rendered.contains("GetExampleParams"));
        assert!(!rendered.contains("GetExampleResponseN200"));
        assert!(!rendered.contains("GetExampleResponseN400"));
        // Allowlisted operations keep their inline Params and non-$ref 200 DTO,
        // while omitting redundant bare-$ref Problem error aliases.
        assert!(rendered.contains("pub struct GetTradingProviderMarketHistoryParams {"));
        assert!(rendered.contains("pub struct GetTradingProviderMarketHistoryResponseN200 {"));
        assert!(!rendered.contains("GetTradingProviderMarketHistoryResponseN400"));
    }
}
