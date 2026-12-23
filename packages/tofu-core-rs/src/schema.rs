//! Provider tool-schema projection: the final tool boundary
//! (`packages/tofu-core-rs/src/tools_catalog`), the root-object relaxation
//! every model receives (`_project_moonshot_root_object`), Kimi's MFJS
//! applicator rewrites (`_normalize_provider_schema_anyof_types`), its subset
//! projection and validator (`packages/tofu-core-rs/src/tools_catalog`) and the strict
//! required/properties check (`_required_property_error`).
//!
//! A schema Python rejects drops its tool and records an isolation, exactly as
//! Python does; a Python exception (a `TypeError` from a malformed `required`)
//! is reproduced as `Error::Raised`. Only a non-function legacy envelope, a
//! non-string tool name and a non-object `properties` merged into an `anyOf`
//! branch return `Unsupported`.
//!
//! Python walks nested keywords in frozenset order, which varies per process;
//! it decides only which of several violations a dropped tool reports, so the
//! isolation `detail` is informative, not compared.

use serde_json::{json, Map, Value};

use crate::canonical::{Error, Result, Unsupported};
use crate::pyjson::{dumps_sorted_ascii, truthy};
use crate::route::is_kimi;

type Msg = Map<String, Value>;

/// A schema violation (the tool is dropped) or a core error that aborts the
/// request.
enum Fail {
    Schema(String),
    Core(Error),
}

impl From<Error> for Fail {
    fn from(error: Error) -> Self {
        Self::Core(error)
    }
}

type R<T> = std::result::Result<T, Fail>;

fn schema_err<T>(message: String) -> R<T> {
    Err(Fail::Schema(message))
}

fn type_error<T>(message: String) -> R<T> {
    Err(Fail::Core(Error::raised("TypeError", message)))
}

fn unsupported<T>(what: &str) -> R<T> {
    Err(Fail::Core(Unsupported(what.to_owned()).into()))
}

// ── Python value semantics ────────────────────────────────────────────────

use tofu_contracts::py_compat::py_eq;

fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn iterate(value: &Value) -> Option<Vec<Value>> {
    match value {
        Value::Array(items) => Some(items.clone()),
        Value::String(text) => Some(text.chars().map(|c| Value::String(c.into())).collect()),
        Value::Object(map) => Some(map.keys().map(|k| Value::String(k.clone())).collect()),
        _ => None,
    }
}

/// `list(value or ())`.
fn py_list(value: Option<&Value>) -> R<Vec<Value>> {
    match value {
        Some(value) if truthy(Some(value)) => match iterate(value) {
            Some(items) => Ok(items),
            None => type_error(format!("'{}' object is not iterable", py_type(value))),
        },
        _ => Ok(Vec::new()),
    }
}

/// `[*(value or ())]`.
fn py_star(value: Option<&Value>) -> R<Vec<Value>> {
    match value {
        Some(value) if truthy(Some(value)) => match iterate(value) {
            Some(items) => Ok(items),
            None => type_error(format!(
                "Value after * must be an iterable, not {}",
                py_type(value)
            )),
        },
        _ => Ok(Vec::new()),
    }
}

fn check_hashable<'a>(items: impl IntoIterator<Item = &'a Value>) -> R<()> {
    for item in items {
        if matches!(item, Value::Array(_) | Value::Object(_)) {
            return type_error(format!("unhashable type: '{}'", py_type(item)));
        }
    }
    Ok(())
}

fn py_contains(items: &[Value], item: &Value) -> bool {
    items.iter().any(|known| py_eq(known, item))
}

/// `list(dict.fromkeys(items))`.
fn fromkeys(items: Vec<Value>) -> R<Vec<Value>> {
    check_hashable(&items)?;
    let mut out: Vec<Value> = Vec::new();
    for item in items {
        if !py_contains(&out, &item) {
            out.push(item);
        }
    }
    Ok(out)
}

fn present<'a>(map: &'a Msg, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|value| !value.is_null())
}

fn without_keys(map: &Msg, keys: &[&str]) -> Msg {
    map.iter()
        .filter(|(key, _)| !keys.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn object_root(rest: &Msg, drop: &[&str]) -> Msg {
    let mut projected = Msg::new();
    projected.insert("type".to_owned(), json!("object"));
    for (key, value) in rest {
        if key != "type" && !drop.contains(&key.as_str()) {
            projected.insert(key.clone(), value.clone());
        }
    }
    projected
}

// ── JSON-Schema type unions ───────────────────────────────────────────────

const INSTANCE_TYPES: [&str; 7] = [
    "array", "boolean", "integer", "null", "number", "object", "string",
];

/// `_schema_type_names`.
fn type_names(value: Option<&Value>, path: &str) -> R<Vec<String>> {
    let candidates: Vec<&Value> = match value {
        Some(Value::String(_)) => vec![value.expect("matched")],
        Some(Value::Array(items)) if !items.is_empty() => items.iter().collect(),
        _ => {
            return schema_err(format!(
                "{path}.type must be a type name or non-empty type array"
            ))
        }
    };
    let mut names: Vec<String> = Vec::new();
    for candidate in &candidates {
        let Value::String(name) = candidate else {
            return schema_err(format!("{path}.type must contain only type names"));
        };
        names.push(name.clone());
    }
    let invalid: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| !INSTANCE_TYPES.contains(name))
        .collect();
    if !invalid.is_empty() {
        return schema_err(format!(
            "{path}.type contains unknown names: {}",
            invalid.join(", ")
        ));
    }
    let mut unique: Vec<String> = Vec::new();
    for name in names {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    Ok(unique)
}

/// `_intersect_schema_types` (integer ⊂ number).
fn intersect_types(parent: &[String], branch: &[String]) -> Vec<String> {
    let has = |set: &[String], name: &str| set.iter().any(|n| n == name);
    let mut out: Vec<String> = ["null", "boolean", "object", "array", "string"]
        .iter()
        .filter(|name| has(parent, name) && has(branch, name))
        .map(|name| (*name).to_owned())
        .collect();
    let parent_number = has(parent, "number");
    let branch_number = has(branch, "number");
    if parent_number && branch_number {
        out.push("number".to_owned());
    } else if (parent_number || has(parent, "integer")) && (branch_number || has(branch, "integer"))
    {
        out.push("integer".to_owned());
    }
    out
}

fn type_value(types: &[String]) -> Value {
    if types.len() == 1 {
        Value::String(types[0].clone())
    } else {
        json!(types)
    }
}

fn allows_object(schema: &Msg, path: &str) -> R<bool> {
    if !schema.contains_key("type") {
        return Ok(true);
    }
    Ok(type_names(schema.get("type"), path)?
        .iter()
        .any(|n| n == "object"))
}

// ── root object projection (every model) ──────────────────────────────────

/// `_project_moonshot_root_object`: a sound plain-object relaxation of a root
/// union, intersection or non-object type.
fn project_root(schema: &Msg, path: &str) -> R<Msg> {
    if !allows_object(schema, path)? {
        return schema_err(format!("{path}.type must allow object for tool arguments"));
    }
    let combinators: Vec<&str> = ["anyOf", "oneOf", "allOf"]
        .into_iter()
        .filter(|key| schema.contains_key(*key))
        .collect();
    if combinators.len() > 1 {
        return Ok(object_root(schema, &combinators));
    }
    let Some(&combinator) = combinators.first() else {
        if schema.get("type").and_then(Value::as_str) == Some("object") {
            return Ok(schema.clone());
        }
        return Ok(object_root(schema, &[]));
    };
    let branches = match schema.get(combinator) {
        Some(Value::Array(branches)) if !branches.is_empty() => branches,
        _ => {
            return schema_err(format!(
                "{path}.{combinator} must be a non-empty schema array"
            ))
        }
    };
    let empty = Msg::new();
    let mut viable: Vec<&Msg> = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        let branch_path = format!("{path}.{combinator}[{index}]");
        let branch = match branch {
            Value::Bool(false) => {
                if combinator == "allOf" {
                    return Ok(object_root(schema, &[combinator]));
                }
                continue;
            }
            Value::Bool(true) => {
                viable.push(&empty);
                continue;
            }
            Value::Object(branch) => branch,
            _ => return schema_err(format!("{branch_path} must be an object schema")),
        };
        let branch_allows = allows_object(branch, &branch_path)?;
        if combinator == "allOf" && !branch_allows {
            return schema_err(format!(
                "{branch_path}.type is incompatible with object arguments"
            ));
        }
        if branch_allows {
            viable.push(branch);
        }
    }
    if viable.is_empty() {
        return schema_err(format!(
            "{path}.{combinator} has no object-compatible branch"
        ));
    }
    let parent_properties = match present(schema, "properties") {
        None => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => return schema_err(format!("{path}.properties must be an object")),
    };
    let mut merged = parent_properties.cloned().unwrap_or_default();
    let mut candidates: Vec<(String, Vec<Value>, usize)> = Vec::new();
    for (index, branch) in viable.iter().enumerate() {
        let properties = match present(branch, "properties") {
            None => continue,
            Some(Value::Object(map)) => map,
            Some(_) => {
                return schema_err(format!(
                    "{path}.{combinator}[{index}].properties must be an object"
                ))
            }
        };
        for (name, child) in properties {
            if merged.contains_key(name) {
                continue;
            }
            match candidates.iter_mut().find(|(known, _, _)| known == name) {
                Some((_, values, presence)) => {
                    values.push(child.clone());
                    *presence += 1;
                }
                None => candidates.push((name.clone(), vec![child.clone()], 1)),
            }
        }
    }
    for (name, values, presence) in candidates {
        let mut unique: Vec<Value> = Vec::new();
        for value in values {
            if !py_contains(&unique, &value) {
                unique.push(value);
            }
        }
        let value = if combinator == "allOf" {
            unique.swap_remove(0)
        } else if presence < viable.len() {
            json!({})
        } else if unique.len() > 1 {
            json!({ "anyOf": unique })
        } else {
            unique.swap_remove(0)
        };
        merged.insert(name, value);
    }
    let parent_required = py_list(schema.get("required"))?;
    let mut branch_required: Vec<Vec<Value>> = Vec::with_capacity(viable.len());
    for branch in &viable {
        branch_required.push(py_list(branch.get("required"))?);
    }
    check_hashable(branch_required.iter().flatten())?;
    let unconditional: Vec<Value> = if combinator == "allOf" {
        branch_required.iter().flatten().cloned().collect()
    } else {
        let mut names = branch_required[0].clone();
        for others in &branch_required[1..] {
            names.retain(|name| py_contains(others, name));
        }
        names
    };
    let mut required = parent_required;
    required.extend(
        branch_required
            .iter()
            .flatten()
            .filter(|name| py_contains(&unconditional, name))
            .cloned(),
    );
    let required = fromkeys(required)?;
    let mut projected = object_root(schema, &[combinator, "properties", "required"]);
    if !merged.is_empty() || parent_properties.is_some() {
        projected.insert("properties".to_owned(), Value::Object(merged));
    }
    if !required.is_empty() {
        projected.insert("required".to_owned(), Value::Array(required));
    }
    if !schema.contains_key("additionalProperties")
        && viable
            .iter()
            .all(|branch| branch.get("additionalProperties") == Some(&Value::Bool(false)))
    {
        projected.insert("additionalProperties".to_owned(), json!(false));
    }
    Ok(projected)
}

// ── Grammar-compatible `$defs`/`definitions`/`$ref` inline compiler ────────

const STRIPPED_GRAMMAR_META_KEYS: [&str; 10] = [
    "$defs",
    "definitions",
    "$ref",
    "$schema",
    "$id",
    "$comment",
    "$vocabulary",
    "$anchor",
    "$dynamicAnchor",
    "$dynamicRef",
];

const INLINE_SINGLE_SCHEMA: [&str; 12] = [
    "additionalItems",
    "additionalProperties",
    "contains",
    "contentSchema",
    "else",
    "if",
    "items",
    "not",
    "propertyNames",
    "then",
    "unevaluatedItems",
    "unevaluatedProperties",
];

/// Structural recursion limit preventing stack overflow on adversarial nested schemas.
const MAX_SCHEMA_DEPTH: usize = 64;
/// Total expanded-node budget for `$ref` inlining, preventing exponential
/// diamond-DAG ("billion laughs") blowup.
const MAX_EXPANDED_SCHEMA_NODES: usize = 8192;

fn pointer_unescape(value: &str) -> String {
    value.replace("~1", "/").replace("~0", "~")
}

fn schema_tree_any(value: &Value, depth: usize, pred: &dyn Fn(&Msg) -> bool) -> bool {
    if depth >= MAX_SCHEMA_DEPTH {
        return false;
    }
    let Value::Object(map) = value else {
        return false;
    };
    if pred(map) {
        return true;
    }
    for key in MAP_OF_SCHEMAS {
        if let Some(Value::Object(children)) = map.get(key) {
            if children
                .values()
                .any(|child| schema_tree_any(child, depth + 1, pred))
            {
                return true;
            }
        }
    }
    if let Some(Value::Object(deps)) = map.get("dependencies") {
        if deps
            .values()
            .any(|child| schema_tree_any(child, depth + 1, pred))
        {
            return true;
        }
    }
    for key in LIST_OF_SCHEMAS {
        if let Some(Value::Array(items)) = map.get(key) {
            if items
                .iter()
                .any(|child| schema_tree_any(child, depth + 1, pred))
            {
                return true;
            }
        }
    }
    for key in INLINE_SINGLE_SCHEMA {
        match map.get(key) {
            Some(child @ Value::Object(_)) if schema_tree_any(child, depth + 1, pred) => {
                return true;
            }
            Some(Value::Array(items))
                if items
                    .iter()
                    .any(|child| schema_tree_any(child, depth + 1, pred)) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn schema_node_needs_inline(value: &Value) -> bool {
    schema_tree_any(value, 0, &|map| {
        map.keys()
            .any(|k| STRIPPED_GRAMMAR_META_KEYS.contains(&k.as_str()))
    })
}

/// Returns true iff any JSON Schema node inside `schema` still declares
/// `$defs`, `definitions`, or `$ref` (ignoring user property names inside
/// `properties` and literal data values in `enum`/`const`/`default`).
pub fn has_schema_defs_or_refs(schema: &Value) -> bool {
    schema_tree_any(schema, 0, &|map| {
        map.contains_key("$defs") || map.contains_key("definitions") || map.contains_key("$ref")
    })
}

struct DefsScope<'a> {
    root: &'a Value,
    /// Stack of scoped (`$defs`, `definitions`) maps from outermost to innermost.
    defs_layers: Vec<&'a Msg>,
    legacy_layers: Vec<&'a Msg>,
}

impl<'a> DefsScope<'a> {
    fn resolve_pointer(&self, reference: &str) -> Option<&'a Value> {
        if reference == "#" {
            return Some(self.root);
        }
        let pointer = reference.strip_prefix("#/")?;
        let segments: Vec<String> = pointer.split('/').map(pointer_unescape).collect();
        if segments.is_empty() {
            return Some(self.root);
        }
        // Check innermost scoped `$defs` / `definitions` first.
        if segments[0] == "$defs" && segments.len() >= 2 {
            for layer in self.defs_layers.iter().rev() {
                if let Some(base) = layer.get(&segments[1]) {
                    return follow_segments(base, &segments[2..]);
                }
            }
        } else if segments[0] == "definitions" && segments.len() >= 2 {
            for layer in self.legacy_layers.iter().rev() {
                if let Some(base) = layer.get(&segments[1]) {
                    return follow_segments(base, &segments[2..]);
                }
            }
        }
        follow_segments(self.root, &segments)
    }
}

fn follow_segments<'a>(mut current: &'a Value, segments: &[String]) -> Option<&'a Value> {
    for seg in segments {
        match current {
            Value::Object(map) => current = map.get(seg)?,
            Value::Array(arr) => {
                let idx = seg.parse::<usize>().ok()?;
                current = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

/// Non-recursive structural fallback emitted when a cyclic `$ref` points to an
/// ancestor already on the active expansion stack. Preserves coarse JSON type
/// constraints without emitting `$ref` or `$defs`.
fn cyclic_ref_fallback(target: &Value) -> Msg {
    let mut out = Msg::new();
    let Value::Object(map) = target else {
        return out;
    };
    if let Some(desc) = map.get("description").filter(|v| v.is_string()) {
        out.insert("description".to_owned(), desc.clone());
    }
    if let Some(ty) = map.get("type") {
        let valid_ty = ty.is_string()
            || ty
                .as_array()
                .is_some_and(|arr| !arr.is_empty() && arr.iter().all(Value::is_string));
        if valid_ty {
            out.insert("type".to_owned(), ty.clone());
            return out;
        }
    }
    for combinator in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = map.get(combinator) {
            let mut shells: Vec<Value> = Vec::new();
            let mut unconstrained = false;
            for branch in branches {
                let Value::Object(bmap) = branch else {
                    unconstrained = true;
                    break;
                };
                if let Some(bty) = bmap.get("type").filter(|v| v.is_string()) {
                    let shell = json!({ "type": bty });
                    if !py_contains(&shells, &shell) {
                        shells.push(shell);
                    }
                } else if bmap.contains_key("properties")
                    || bmap.contains_key("additionalProperties")
                {
                    let shell = json!({ "type": "object" });
                    if !py_contains(&shells, &shell) {
                        shells.push(shell);
                    }
                } else if bmap.contains_key("items") || bmap.contains_key("prefixItems") {
                    let shell = json!({ "type": "array" });
                    if !py_contains(&shells, &shell) {
                        shells.push(shell);
                    }
                } else {
                    unconstrained = true;
                    break;
                }
            }
            if !unconstrained && !shells.is_empty() {
                if shells.len() == 1 {
                    if let Some(ty) = shells[0].get("type").cloned() {
                        out.insert("type".to_owned(), ty);
                    }
                } else {
                    out.insert("anyOf".to_owned(), Value::Array(shells));
                }
                return out;
            }
        }
    }
    if map.contains_key("properties") || map.contains_key("additionalProperties") {
        out.insert("type".to_owned(), json!("object"));
    } else if map.contains_key("items") || map.contains_key("prefixItems") {
        out.insert("type".to_owned(), json!("array"));
    }
    out
}

fn expand_schema_node<'a>(
    node: &'a Value,
    scope: &mut DefsScope<'a>,
    resolving: &mut Vec<String>,
    depth: usize,
    remaining_nodes: &mut usize,
) -> Value {
    let Value::Object(map) = node else {
        return node.clone();
    };
    if depth >= MAX_SCHEMA_DEPTH || *remaining_nodes == 0 {
        return Value::Object(cyclic_ref_fallback(node));
    }
    *remaining_nodes -= 1;

    let pushed_defs = if let Some(Value::Object(d)) = map.get("$defs") {
        scope.defs_layers.push(d);
        true
    } else {
        false
    };
    let pushed_legacy = if let Some(Value::Object(d)) = map.get("definitions") {
        scope.legacy_layers.push(d);
        true
    } else {
        false
    };

    let expanded = if let Some(ref_val) = map.get("$ref") {
        let mut base = match ref_val.as_str() {
            Some(ref_str) if ref_str.starts_with('#') => {
                if let Some(target) = scope.resolve_pointer(ref_str) {
                    if resolving.iter().any(|active| active == ref_str)
                        || depth + 1 >= MAX_SCHEMA_DEPTH
                        || *remaining_nodes == 0
                    {
                        Value::Object(cyclic_ref_fallback(target))
                    } else {
                        resolving.push(ref_str.to_owned());
                        let inlined = expand_schema_node(
                            target,
                            scope,
                            resolving,
                            depth + 1,
                            remaining_nodes,
                        );
                        resolving.pop();
                        inlined
                    }
                } else {
                    Value::Object(Msg::new())
                }
            }
            // Non-string `$ref` or external URI: drop `$ref`, keep sibling constraints.
            _ => Value::Object(Msg::new()),
        };

        // Expand any Draft 2020-12 sibling keywords alongside `$ref` and merge
        // them on top of the resolved target object.
        let siblings = expand_schema_object_fields(map, scope, resolving, depth, remaining_nodes);
        if !siblings.is_empty() {
            let mut merged = match base {
                Value::Object(m) => m,
                _ => Msg::new(),
            };
            for (k, v) in siblings {
                merged.insert(k, v);
            }
            base = Value::Object(merged);
        } else if !base.is_object() {
            base = Value::Object(Msg::new());
        }
        base
    } else {
        Value::Object(expand_schema_object_fields(
            map,
            scope,
            resolving,
            depth,
            remaining_nodes,
        ))
    };

    if pushed_legacy {
        scope.legacy_layers.pop();
    }
    if pushed_defs {
        scope.defs_layers.pop();
    }
    expanded
}

fn expand_schema_object_fields<'a>(
    map: &'a Msg,
    scope: &mut DefsScope<'a>,
    resolving: &mut Vec<String>,
    depth: usize,
    remaining_nodes: &mut usize,
) -> Msg {
    let mut out = Msg::new();
    for (key, value) in map {
        if STRIPPED_GRAMMAR_META_KEYS.contains(&key.as_str()) {
            continue;
        }
        if MAP_OF_SCHEMAS.contains(&key.as_str()) {
            if let Value::Object(children) = value {
                let mut child_out = Msg::new();
                for (name, child) in children {
                    child_out.insert(
                        name.clone(),
                        expand_schema_node(child, scope, resolving, depth + 1, remaining_nodes),
                    );
                }
                out.insert(key.clone(), Value::Object(child_out));
                continue;
            }
        }
        if key == "dependencies" {
            if let Value::Object(children) = value {
                let mut child_out = Msg::new();
                for (name, child) in children {
                    let expanded = if child.is_object() {
                        expand_schema_node(child, scope, resolving, depth + 1, remaining_nodes)
                    } else {
                        child.clone()
                    };
                    child_out.insert(name.clone(), expanded);
                }
                out.insert(key.clone(), Value::Object(child_out));
                continue;
            }
        }
        if LIST_OF_SCHEMAS.contains(&key.as_str()) {
            if let Value::Array(items) = value {
                let expanded: Vec<Value> = items
                    .iter()
                    .map(|item| {
                        expand_schema_node(item, scope, resolving, depth + 1, remaining_nodes)
                    })
                    .collect();
                out.insert(key.clone(), Value::Array(expanded));
                continue;
            }
        }
        if INLINE_SINGLE_SCHEMA.contains(&key.as_str()) {
            match value {
                Value::Object(_) => {
                    out.insert(
                        key.clone(),
                        expand_schema_node(value, scope, resolving, depth + 1, remaining_nodes),
                    );
                    continue;
                }
                Value::Array(items) => {
                    let expanded: Vec<Value> = items
                        .iter()
                        .map(|item| {
                            expand_schema_node(item, scope, resolving, depth + 1, remaining_nodes)
                        })
                        .collect();
                    out.insert(key.clone(), Value::Array(expanded));
                    continue;
                }
                _ => {}
            }
        }
        out.insert(key.clone(), value.clone());
    }
    out
}

/// Compile any JSON Schema into a strict grammar-converter-compatible schema by
/// cycle-safely inlining all local `$defs`/`definitions` and `#/...` `$ref`
/// pointers and stripping unsupported grammar meta-fields (`$defs`,
/// `definitions`, `$ref`, `$schema`, `$id`, `$comment`, `$vocabulary`,
/// `$anchor`, `$dynamicAnchor`, `$dynamicRef`).
///
/// Zero-copy/zero-reorder fast path when the schema contains no definitions,
/// references, or stripped meta-fields.
pub fn inline_schema_defs(schema: &Value) -> Value {
    if !schema_node_needs_inline(schema) {
        return schema.clone();
    }
    let mut scope = DefsScope {
        root: schema,
        defs_layers: Vec::new(),
        legacy_layers: Vec::new(),
    };
    // Seed `#` on the active stack so self-references to root (`"$ref": "#"`)
    // break cleanly without duplicating the entire root document.
    let mut resolving = vec!["#".to_owned()];
    let mut remaining_nodes = MAX_EXPANDED_SCHEMA_NODES;
    expand_schema_node(schema, &mut scope, &mut resolving, 0, &mut remaining_nodes)
}

/// Compile a schema fragment `schema` extracted from an enclosing contract
/// document `root` (whose top-level `$defs` / `definitions` provide the target
/// pointers for `#/$defs/...` and `#/definitions/...` references).
///
/// Always emits a self-contained, grammar-compatible JSON Schema with zero
/// `$defs`, `definitions`, `$ref`, or stripped `$`-meta-fields.
pub fn inline_schema_defs_with_root(schema: &Value, root: &Value) -> Value {
    if !schema_node_needs_inline(schema) {
        return schema.clone();
    }
    let mut defs_layers = Vec::new();
    let mut legacy_layers = Vec::new();
    if let Some(root_map) = root.as_object() {
        if let Some(Value::Object(d)) = root_map.get("$defs") {
            defs_layers.push(d);
        }
        if let Some(Value::Object(d)) = root_map.get("definitions") {
            legacy_layers.push(d);
        }
    }
    let mut scope = DefsScope {
        root,
        defs_layers,
        legacy_layers,
    };
    let mut resolving = vec!["#".to_owned()];
    let mut remaining_nodes = MAX_EXPANDED_SCHEMA_NODES;
    expand_schema_node(schema, &mut scope, &mut resolving, 0, &mut remaining_nodes)
}

/// Compile any `$defs`/`definitions`/`$ref` inside an OpenAI or flat tool
/// definition's `function.parameters`, `parameters`, or `input_schema` using
/// the canonical [`inline_schema_defs`] compiler (fast no-op when clean).
pub fn inline_tool_definition_defs(tool: &Value) -> Value {
    let Some(map) = tool.as_object() else {
        return tool.clone();
    };
    if let Some(Value::Object(func)) = map.get("function") {
        if let Some(params) = func.get("parameters") {
            if schema_node_needs_inline(params) {
                let mut out_tool = map.clone();
                let mut out_func = func.clone();
                out_func.insert("parameters".to_owned(), inline_schema_defs(params));
                out_tool.insert("function".to_owned(), Value::Object(out_func));
                return Value::Object(out_tool);
            }
        }
        return tool.clone();
    }
    for key in ["parameters", "input_schema"] {
        if let Some(params) = map.get(key) {
            if schema_node_needs_inline(params) {
                let mut out_tool = map.clone();
                out_tool.insert(key.to_owned(), inline_schema_defs(params));
                return Value::Object(out_tool);
            }
        }
    }
    tool.clone()
}

fn inline_schema_defs_map(schema: &Msg) -> Msg {
    let wrapped = Value::Object(schema.clone());
    if !schema_node_needs_inline(&wrapped) {
        return schema.clone();
    }
    match inline_schema_defs(&wrapped) {
        Value::Object(map) => map,
        _ => Msg::new(),
    }
}

/// Sanitize a structured-output JSON Schema (for `response_format` /
/// `json_schema` / `output_config`) so strict upstream grammar compilers never
/// encounter `$defs`, `definitions`, `$ref`, or unsupported `$`-meta-fields.
pub fn sanitize_structured_output_schema(schema: &Value) -> Value {
    inline_schema_defs(schema)
}

/// Sanitize an OpenAI / Responses `response_format` object in place, compiling
/// any embedded `json_schema.schema`, `format.schema`, or top-level `schema`
/// through [`sanitize_structured_output_schema`].
pub fn sanitize_response_format(response_format: &Value) -> Value {
    let Value::Object(map) = response_format else {
        return response_format.clone();
    };
    let mut out = map.clone();
    if let Some(Value::Object(js)) = out.get_mut("json_schema") {
        if let Some(inner_schema) = js.get("schema").cloned() {
            js.insert(
                "schema".to_owned(),
                sanitize_structured_output_schema(&inner_schema),
            );
        }
    }
    if let Some(Value::Object(fmt)) = out.get_mut("format") {
        if let Some(inner_schema) = fmt.get("schema").cloned() {
            fmt.insert(
                "schema".to_owned(),
                sanitize_structured_output_schema(&inner_schema),
            );
        }
    }
    if let Some(top_schema) = out.get("schema").cloned() {
        out.insert(
            "schema".to_owned(),
            sanitize_structured_output_schema(&top_schema),
        );
    }
    Value::Object(out)
}

/// Sanitize every structured-output schema container (`response_format`,
/// `output_config.format`, `text.format`) present on an outbound provider
/// request body so no `$defs`/`definitions`/`$ref` ever reaches an upstream
/// grammar compiler.
pub fn sanitize_body_response_schemas(body: &mut Msg) {
    if let Some(rf) = body.get("response_format").cloned() {
        let sanitized = sanitize_response_format(&rf);
        if sanitized != rf {
            body.insert("response_format".to_owned(), sanitized);
        }
    }
    for container in ["output_config", "text"] {
        if let Some(Value::Object(obj)) = body.get_mut(container) {
            if let Some(fmt) = obj.get("format").cloned() {
                let sanitized = sanitize_response_format(&fmt);
                if sanitized != fmt {
                    obj.insert("format".to_owned(), sanitized);
                }
            }
        }
    }
}

// ── Kimi applicator normalization ─────────────────────────────────────────

const MAP_OF_SCHEMAS: [&str; 3] = ["dependentSchemas", "patternProperties", "properties"];
const LIST_OF_SCHEMAS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];
const SINGLE_SCHEMA: [&str; 11] = [
    "additionalProperties",
    "contains",
    "contentSchema",
    "else",
    "if",
    "items",
    "not",
    "propertyNames",
    "then",
    "unevaluatedItems",
    "unevaluatedProperties",
];

fn merge_all_of(schema: &Msg, path: &str) -> R<Msg> {
    let all_of = match schema.get("allOf") {
        Some(Value::Array(all_of)) if !all_of.is_empty() => all_of,
        _ => return schema_err(format!("{path}.allOf must be a non-empty schema array")),
    };
    let mut merged = without_keys(schema, &["allOf"]);
    for (index, branch) in all_of.iter().enumerate() {
        let branch = match branch {
            Value::Bool(true) => continue,
            Value::Bool(false) => {
                merged = without_keys(schema, &["allOf"]);
                break;
            }
            Value::Object(branch) => branch,
            _ => return schema_err(format!("{path}.allOf[{index}] must be an object schema")),
        };
        for (key, value) in branch {
            let Some(current) = merged.get(key) else {
                merged.insert(key.clone(), value.clone());
                continue;
            };
            if py_eq(current, value) {
                continue;
            }
            let replacement = match (key.as_str(), current, value) {
                ("required", Value::Array(left), Value::Array(right)) => Some(Value::Array(
                    fromkeys(left.iter().chain(right).cloned().collect())?,
                )),
                ("properties", Value::Object(left), Value::Object(right)) => {
                    let mut combined = left.clone();
                    for (name, child) in right {
                        combined
                            .entry(name.clone())
                            .or_insert_with(|| child.clone());
                    }
                    Some(Value::Object(combined))
                }
                ("type", _, _) => {
                    let left = type_names(Some(current), path)?;
                    let right = type_names(Some(value), path)?;
                    let intersection = intersect_types(&left, &right);
                    if intersection.is_empty() {
                        return schema_err(format!(
                            "{path}.allOf has incompatible type constraints"
                        ));
                    }
                    Some(type_value(&intersection))
                }
                ("additionalProperties", _, _)
                    if current == &Value::Bool(false) || value == &Value::Bool(false) =>
                {
                    Some(json!(false))
                }
                _ => None,
            };
            if let Some(replacement) = replacement {
                merged.insert(key.clone(), replacement);
            }
        }
    }
    Ok(merged)
}

/// `type` beside `anyOf`, distributed over the branches. `None` when no
/// branch survives: Python then drops `anyOf` and returns without visiting
/// children.
fn distribute_type(result: &Msg, path: &str) -> R<Option<Msg>> {
    let any_of = match result.get("anyOf") {
        Some(Value::Array(any_of)) if !any_of.is_empty() => any_of,
        _ => return schema_err(format!("{path}.anyOf must be a non-empty schema array")),
    };
    let parent_type = &result["type"];
    let parent_types = type_names(Some(parent_type), path)?;
    let mut branches: Vec<Value> = Vec::new();
    for (index, branch) in any_of.iter().enumerate() {
        let branch_path = format!("{path}.anyOf[{index}]");
        let branch = match branch {
            Value::Bool(false) => continue,
            Value::Bool(true) => {
                branches.push(json!({ "type": parent_type }));
                continue;
            }
            Value::Object(branch) => branch,
            _ => return schema_err(format!("{branch_path} must be an object schema")),
        };
        let Some(branch_type) = branch.get("type") else {
            let mut typed = Msg::new();
            typed.insert("type".to_owned(), parent_type.clone());
            typed.extend(branch.clone());
            branches.push(Value::Object(typed));
            continue;
        };
        let branch_types = type_names(Some(branch_type), &branch_path)?;
        let intersection = intersect_types(&parent_types, &branch_types);
        if intersection.is_empty() {
            continue;
        }
        let normalized = type_value(&intersection);
        let mut branch = branch.clone();
        if !py_eq(&normalized, branch_type) {
            branch.insert("type".to_owned(), normalized);
        }
        branches.push(Value::Object(branch));
    }
    if branches.is_empty() {
        return Ok(None);
    }
    let mut distributed = without_keys(result, &["type"]);
    distributed.insert("anyOf".to_owned(), Value::Array(branches));
    Ok(Some(distributed))
}

/// Parent `properties`/`required`/`additionalProperties` folded into every
/// object-capable `anyOf` branch.
fn fold_into_branches(result: &Msg, path: &str) -> R<Option<Msg>> {
    let sibling_keys: Vec<&str> = ["properties", "required", "additionalProperties"]
        .into_iter()
        .filter(|key| result.contains_key(*key))
        .collect();
    let any_of = match result.get("anyOf") {
        Some(Value::Array(any_of)) if !any_of.is_empty() => any_of,
        _ => return Ok(None),
    };
    if sibling_keys.is_empty() || !any_of.iter().all(Value::is_object) {
        return Ok(None);
    }
    let mut folded: Vec<Value> = Vec::new();
    for branch in any_of {
        let branch = branch.as_object().expect("checked object");
        if branch.contains_key("type")
            && !type_names(branch.get("type"), path)?
                .iter()
                .any(|n| n == "object")
        {
            folded.push(Value::Object(branch.clone()));
            continue;
        }
        let mut merged = branch.clone();
        if let Some(Value::Object(parent)) = result.get("properties") {
            if !parent.is_empty() {
                let mut combined = parent.clone();
                match merged.get("properties") {
                    Some(Value::Object(own)) => {
                        for (name, child) in own {
                            combined.insert(name.clone(), child.clone());
                        }
                    }
                    Some(value) if truthy(Some(value)) => {
                        return unsupported("non-object properties folded into anyOf");
                    }
                    _ => {}
                }
                merged.insert("properties".to_owned(), Value::Object(combined));
            }
        }
        if let Some(Value::Array(parent)) = result.get("required") {
            if !parent.is_empty() {
                let mut names = parent.clone();
                names.extend(py_star(merged.get("required"))?);
                merged.insert("required".to_owned(), Value::Array(fromkeys(names)?));
            }
        }
        match present(result, "additionalProperties") {
            Some(Value::Bool(false)) => {
                merged.insert("additionalProperties".to_owned(), json!(false));
            }
            Some(value) if !merged.contains_key("additionalProperties") => {
                merged.insert("additionalProperties".to_owned(), value.clone());
            }
            _ => {}
        }
        folded.push(Value::Object(merged));
    }
    let mut out = Msg::new();
    for (key, value) in result {
        if key == "anyOf" {
            out.insert(key.clone(), Value::Array(folded.clone()));
        } else if !sibling_keys.contains(&key.as_str()) {
            out.insert(key.clone(), value.clone());
        }
    }
    Ok(Some(out))
}

/// `_normalize_provider_schema_anyof_types`.
fn normalize_applicators(schema: &Msg, path: &str) -> R<Msg> {
    normalize_applicators_depth(schema, path, 0)
}

fn normalize_applicators_depth(schema: &Msg, path: &str, depth: usize) -> R<Msg> {
    if depth >= MAX_SCHEMA_DEPTH {
        return schema_err(format!(
            "{path} exceeds maximum schema nesting depth ({MAX_SCHEMA_DEPTH})"
        ));
    }
    let mut result = schema.clone();
    if result.contains_key("allOf") {
        if result.contains_key("anyOf") || result.contains_key("oneOf") {
            result.shift_remove("allOf");
        } else {
            result = merge_all_of(&result, path)?;
        }
    }
    if result.contains_key("oneOf") {
        if result.contains_key("anyOf") {
            result.shift_remove("oneOf");
        } else {
            if !matches!(result.get("oneOf"), Some(Value::Array(items)) if !items.is_empty()) {
                return schema_err(format!("{path}.oneOf must be a non-empty schema array"));
            }
            result = result
                .into_iter()
                .map(|(key, value)| {
                    if key == "oneOf" {
                        ("anyOf".to_owned(), value)
                    } else {
                        (key, value)
                    }
                })
                .collect();
        }
    }
    if let Some(constant) = result.shift_remove("const") {
        let (key, value) = match &constant {
            Value::String(_) | Value::Number(_) => ("enum", json!([constant])),
            Value::Bool(_) => ("type", json!("boolean")),
            Value::Null => ("type", json!("null")),
            Value::Object(_) => ("type", json!("object")),
            Value::Array(_) => ("type", json!("array")),
        };
        result.entry(key.to_owned()).or_insert(value);
    }
    if result.get("type").is_some_and(Value::is_array) && !result.contains_key("anyOf") {
        let names = type_names(result.get("type"), path)?;
        result.shift_remove("type");
        let branches: Vec<Value> = names.iter().map(|name| json!({ "type": name })).collect();
        result.insert("anyOf".to_owned(), Value::Array(branches));
    }
    if result.contains_key("type") && result.contains_key("anyOf") {
        match distribute_type(&result, path)? {
            Some(distributed) => result = distributed,
            None => {
                result.shift_remove("anyOf");
                return Ok(result);
            }
        }
    }
    if result.contains_key("anyOf") {
        if let Some(folded) = fold_into_branches(&result, path)? {
            result = folded;
        }
    }
    for key in MAP_OF_SCHEMAS {
        if let Some(Value::Object(children)) = result.get_mut(key) {
            for (name, child) in children.iter_mut() {
                if let Value::Object(map) = child {
                    *map = normalize_applicators_depth(
                        map,
                        &format!("{path}.{key}.{name}"),
                        depth + 1,
                    )?;
                }
            }
        }
    }
    for key in LIST_OF_SCHEMAS {
        if let Some(Value::Array(children)) = result.get_mut(key) {
            for (index, child) in children.iter_mut().enumerate() {
                if let Value::Object(map) = child {
                    *map = normalize_applicators_depth(
                        map,
                        &format!("{path}.{key}[{index}]"),
                        depth + 1,
                    )?;
                }
            }
        }
    }
    for key in SINGLE_SCHEMA {
        match result.get_mut(key) {
            Some(Value::Object(map)) => {
                *map = normalize_applicators_depth(map, &format!("{path}.{key}"), depth + 1)?;
            }
            Some(Value::Array(items)) => {
                for (index, item) in items.iter_mut().enumerate() {
                    if let Value::Object(map) = item {
                        *map = normalize_applicators_depth(
                            map,
                            &format!("{path}.{key}[{index}]"),
                            depth + 1,
                        )?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(result)
}

// ── MFJS subset projection (packages/tofu-core-rs/src/tools_catalog) ─────────────────

const MFJS_KEYS: [&str; 9] = [
    "additionalProperties",
    "anyOf",
    "default",
    "description",
    "enum",
    "items",
    "properties",
    "required",
    "type",
];
const MFJS_TYPES: [&str; 7] = INSTANCE_TYPES;

fn enum_kind(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "string",
        Value::Number(n) if n.is_f64() => "number",
        Value::Number(_) => "integer",
        _ => "",
    }
}

fn valid_enum(value: &Value) -> bool {
    let Value::Array(items) = value else {
        return false;
    };
    let Some(first) = items.first() else {
        return false;
    };
    let kind = enum_kind(first);
    !kind.is_empty() && items.iter().all(|item| enum_kind(item) == kind)
}

struct MfjsProjection;

impl MfjsProjection {
    /// `_project_node`: projects a `$defs`-inlined schema into strict MFJS
    /// (zero `$defs`, zero `definitions`, zero `$ref`).
    fn node(&self, schema: &Value, path: &str, depth: usize) -> R<Value> {
        if depth >= MAX_SCHEMA_DEPTH {
            return schema_err(format!(
                "{path} exceeds maximum schema nesting depth ({MAX_SCHEMA_DEPTH})"
            ));
        }
        let map = match schema {
            Value::Bool(_) => return Ok(json!({})),
            Value::Object(map) => map,
            _ => return schema_err(format!("{path} must be an object schema")),
        };
        let mut out = Msg::new();
        let mut saw_pattern_properties = false;
        let mut saw_tuple_items = false;
        for (key, value) in map {
            let key_path = format!("{path}.{key}");
            match key.as_str() {
                "definitions" | "$defs" | "$ref" => continue,
                "patternProperties" => saw_pattern_properties = true,
                "prefixItems" => saw_tuple_items = true,
                "items" if value.is_array() => saw_tuple_items = true,
                "description" => {
                    if value.is_string() {
                        out.insert(key.to_owned(), value.clone());
                    }
                }
                "default" | "type" | "required" => {
                    out.insert(key.to_owned(), value.clone());
                }
                "enum" => {
                    if valid_enum(value) {
                        out.insert(key.to_owned(), value.clone());
                    }
                }
                "properties" => {
                    let Value::Object(properties) = value else {
                        return schema_err(format!("{key_path} must be an object"));
                    };
                    let mut projected = Msg::new();
                    for (name, child) in properties {
                        projected.insert(
                            name.clone(),
                            self.node(child, &format!("{key_path}.{name}"), depth + 1)?,
                        );
                    }
                    out.insert(key.to_owned(), Value::Object(projected));
                }
                "anyOf" => {
                    let branches = match value {
                        Value::Array(branches) if !branches.is_empty() => branches,
                        _ => return schema_err(format!("{key_path} must be a non-empty array")),
                    };
                    let mut projected = Vec::new();
                    let mut unconstrained = false;
                    for (index, branch) in branches.iter().enumerate() {
                        match branch {
                            Value::Bool(false) => continue,
                            Value::Bool(true) => {
                                unconstrained = true;
                                break;
                            }
                            _ => {}
                        }
                        let child =
                            self.node(branch, &format!("{key_path}[{index}]"), depth + 1)?;
                        let empty = child.as_object().is_some_and(Map::is_empty);
                        projected.push(child);
                        if empty {
                            unconstrained = true;
                            break;
                        }
                    }
                    if !unconstrained && !projected.is_empty() {
                        out.insert(key.to_owned(), Value::Array(projected));
                    }
                }
                "additionalProperties" => {
                    let projected = match value {
                        Value::Bool(_) => value.clone(),
                        Value::Object(_) => self.node(value, &key_path, depth + 1)?,
                        _ => json!(true),
                    };
                    out.insert(key.to_owned(), projected);
                }
                "items" => {
                    let projected = match value {
                        Value::Object(_) => self.node(value, &key_path, depth + 1)?,
                        _ => json!({}),
                    };
                    out.insert(key.to_owned(), projected);
                }
                _ => {}
            }
        }
        if saw_pattern_properties && out.get("additionalProperties") != Some(&json!(true)) {
            out.insert("additionalProperties".to_owned(), json!(true));
        }
        if saw_tuple_items {
            out.insert("items".to_owned(), json!({}));
        }
        if let Some(Value::Array(required)) = out.get("required") {
            if required.iter().all(Value::is_string) {
                let mut properties = match out.get("properties") {
                    Some(Value::Object(map)) => map.clone(),
                    _ => Msg::new(),
                };
                let missing: Vec<String> = required
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|name| !properties.contains_key(*name))
                    .map(str::to_owned)
                    .collect();
                if !missing.is_empty() {
                    for name in missing {
                        properties.insert(name, json!({}));
                    }
                    out.insert("properties".to_owned(), Value::Object(properties));
                }
            }
        }
        Ok(Value::Object(out))
    }
}

/// `project_mfjs_schema`.
fn project_mfjs(schema: &Msg, path: &str) -> R<Value> {
    MfjsProjection.node(&Value::Object(schema.clone()), path, 0)
}

/// `_schema_error`: the first documented MFJS violation.
fn mfjs_error(schema: &Value, path: &str, root: bool) -> Option<String> {
    mfjs_error_depth(schema, path, root, 0)
}

fn mfjs_error_depth(schema: &Value, path: &str, root: bool, depth: usize) -> Option<String> {
    if depth >= MAX_SCHEMA_DEPTH {
        return Some(format!(
            "{path} exceeds maximum schema nesting depth ({MAX_SCHEMA_DEPTH})"
        ));
    }
    let Value::Object(map) = schema else {
        return Some(format!("{path} must be an object schema"));
    };
    if let Some(key) = map.keys().find(|key| !MFJS_KEYS.contains(&key.as_str())) {
        return Some(format!("{path} has unsupported MFJS keyword: {key}"));
    }
    if root {
        if map.get("type").and_then(Value::as_str) != Some("object") {
            return Some(format!(
                "{path}.type is required and must be object for Kimi"
            ));
        }
        if map.contains_key("anyOf") {
            return Some(format!(
                "{path}.anyOf cannot remain at a tool-parameter root"
            ));
        }
    }
    if let Some(raw_type) = present(map, "type") {
        if !raw_type
            .as_str()
            .is_some_and(|name| MFJS_TYPES.contains(&name))
        {
            return Some(format!("{path}.type must be one MFJS type string"));
        }
    }
    if map.contains_key("type") && map.contains_key("anyOf") {
        return Some(format!(
            "{path}.type must be declared inside anyOf branches"
        ));
    }
    if let Some(Value::Array(branches)) = map.get("anyOf") {
        for key in ["properties", "required", "additionalProperties"] {
            if map.contains_key(key)
                && branches
                    .iter()
                    .any(|branch| branch.as_object().is_some_and(|b| b.contains_key(key)))
            {
                return Some(format!(
                    "{path}.{key} conflicts with {key} inside anyOf branches; declare it on one side only"
                ));
            }
        }
    }
    if map.get("description").is_some_and(|d| !d.is_string()) {
        return Some(format!("{path}.description must be a string"));
    }
    if map.get("enum").is_some_and(|e| !valid_enum(e)) {
        return Some(format!(
            "{path}.enum must contain one supported scalar type"
        ));
    }
    if let Some(required) = present(map, "required") {
        let Some(required) = required
            .as_array()
            .filter(|names| names.iter().all(Value::is_string))
        else {
            return Some(format!("{path}.required must be an array of strings"));
        };
        let declared = match map.get("properties") {
            Some(Value::Object(properties)) => Some(properties),
            _ => None,
        };
        if let Some(missing) = required
            .iter()
            .filter_map(Value::as_str)
            .find(|name| !declared.is_some_and(|p| p.contains_key(*name)))
        {
            return Some(format!(
                "{path}.required has undeclared property: {missing}"
            ));
        }
    }
    if let Some(properties) = present(map, "properties") {
        let Value::Object(properties) = properties else {
            return Some(format!("{path}.properties must be an object"));
        };
        for (name, child) in properties {
            let error = mfjs_error_depth(
                child,
                &format!("{path}.properties.{name}"),
                false,
                depth + 1,
            );
            if error.is_some() {
                return error;
            }
        }
    }
    if let Some(any_of) = present(map, "anyOf") {
        let Some(branches) = any_of.as_array().filter(|b| !b.is_empty()) else {
            return Some(format!("{path}.anyOf must be a non-empty schema array"));
        };
        for (index, branch) in branches.iter().enumerate() {
            let error =
                mfjs_error_depth(branch, &format!("{path}.anyOf[{index}]"), false, depth + 1);
            if error.is_some() {
                return error;
            }
        }
    }
    if let Some(additional) = present(map, "additionalProperties") {
        if !additional.is_boolean() {
            let error = mfjs_error_depth(
                additional,
                &format!("{path}.additionalProperties"),
                false,
                depth + 1,
            );
            if error.is_some() {
                return error;
            }
        }
    }
    if let Some(items) = present(map, "items") {
        let error = mfjs_error_depth(items, &format!("{path}.items"), false, depth + 1);
        if error.is_some() {
            return error;
        }
    }
    None
}

/// `mfjs_schema_error` at a tool-parameter root.
fn mfjs_schema_error(schema: &Msg, path: &str) -> Option<String> {
    mfjs_error(&Value::Object(schema.clone()), path, true)
}

// ── strict required/properties check (every model) ────────────────────────

/// `_required_property_error`.
fn required_property_error(schema: &Msg, path: &str, inherited: &[String]) -> Option<String> {
    required_property_error_depth(schema, path, inherited, 0)
}

fn required_property_error_depth(
    schema: &Msg,
    path: &str,
    inherited: &[String],
    depth: usize,
) -> Option<String> {
    if depth >= MAX_SCHEMA_DEPTH {
        return Some(format!(
            "{path} exceeds maximum schema nesting depth ({MAX_SCHEMA_DEPTH})"
        ));
    }
    let own: Vec<String> = match schema.get("properties") {
        Some(Value::Object(properties)) => properties.keys().cloned().collect(),
        _ => Vec::new(),
    };
    if let Some(required) = present(schema, "required") {
        let Some(required) = required
            .as_array()
            .filter(|names| names.iter().all(Value::is_string))
        else {
            return Some(format!("{path}.required must be an array of strings"));
        };
        let missing: Vec<&str> = required
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| !own.iter().chain(inherited).any(|known| known == name))
            .collect();
        if !missing.is_empty() {
            return Some(format!(
                "{path}.required references properties not declared at that level: {}",
                missing.join(", ")
            ));
        }
    }
    for key in MAP_OF_SCHEMAS {
        if let Some(Value::Object(children)) = schema.get(key) {
            for (name, child) in children {
                if let Value::Object(child) = child {
                    let error = required_property_error_depth(
                        child,
                        &format!("{path}.{key}.{name}"),
                        &[],
                        depth + 1,
                    );
                    if error.is_some() {
                        return error;
                    }
                }
            }
        }
    }
    for key in LIST_OF_SCHEMAS {
        if let Some(Value::Array(children)) = schema.get(key) {
            for (index, child) in children.iter().enumerate() {
                if let Value::Object(child) = child {
                    let error = required_property_error_depth(
                        child,
                        &format!("{path}.{key}[{index}]"),
                        &own,
                        depth + 1,
                    );
                    if error.is_some() {
                        return error;
                    }
                }
            }
        }
    }
    for key in SINGLE_SCHEMA {
        match schema.get(key) {
            Some(Value::Object(child)) => {
                let error =
                    required_property_error_depth(child, &format!("{path}.{key}"), &[], depth + 1);
                if error.is_some() {
                    return error;
                }
            }
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    if let Value::Object(item) = item {
                        let error = required_property_error_depth(
                            item,
                            &format!("{path}.{key}[{index}]"),
                            &[],
                            depth + 1,
                        );
                        if error.is_some() {
                            return error;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

// ── one tool through the wire boundary ────────────────────────────────────

const PARAMETERS_PATH: &str = "$.function.parameters";

/// `_wire_tool_schema_error` for a function tool.
fn wire_tool_schema_error(parameters: Option<&Value>, kimi: bool) -> Option<String> {
    let parameters = parameters.filter(|p| !p.is_null())?;
    let Value::Object(parameters) = parameters else {
        return Some(format!("{PARAMETERS_PATH} must be an object schema"));
    };
    if has_schema_defs_or_refs(&Value::Object(parameters.clone())) {
        return Some(format!(
            "{PARAMETERS_PATH} contains unexpanded $defs/definitions/$ref"
        ));
    }
    required_property_error(parameters, PARAMETERS_PATH, &[]).or_else(|| {
        if kimi {
            mfjs_schema_error(parameters, PARAMETERS_PATH)
        } else {
            None
        }
    })
}

/// `_source_wire_tool_schema_error`.
fn source_wire_tool_schema_error(parameters: Option<&Value>, kimi: bool) -> Option<String> {
    if !kimi {
        // When source parameters use `$defs`/`definitions`/`$ref`, defer
        // `required_property_error` until after `normalize_parameters` inlines
        // all references so root `$ref` targets are resolved before validation.
        if parameters.is_some_and(schema_node_needs_inline) {
            return None;
        }
        return wire_tool_schema_error(parameters, false);
    }
    match parameters {
        None | Some(Value::Null) | Some(Value::Bool(true)) | Some(Value::Object(_)) => None,
        Some(Value::Bool(false)) => Some(format!(
            "{PARAMETERS_PATH} does not permit object tool arguments"
        )),
        Some(_) => Some(format!("{PARAMETERS_PATH} must be an object schema")),
    }
}

/// `_normalize_provider_tool_schema` for a function tool: inlines all
/// `$defs`/`definitions`/`$ref` pointers for strict grammar converters,
/// projects the root object, and applies MFJS normalization for Kimi.
fn normalize_parameters(parameters: Option<&Value>, kimi: bool) -> R<Option<Value>> {
    let parameters = match parameters {
        None | Some(Value::Null) => return Ok(Some(json!({"type": "object", "properties": {}}))),
        Some(Value::Bool(true)) => return Ok(Some(json!({"type": "object"}))),
        Some(Value::Bool(false)) => {
            return schema_err(format!(
                "{PARAMETERS_PATH} does not permit object tool arguments"
            ))
        }
        Some(Value::Object(parameters)) => parameters,
        Some(_) => return Ok(None),
    };
    let inlined = inline_schema_defs_map(parameters);
    let root = project_root(&inlined, PARAMETERS_PATH)?;
    if !kimi {
        return Ok(Some(Value::Object(root)));
    }
    let normalized = normalize_applicators(&root, PARAMETERS_PATH)?;
    Ok(Some(project_mfjs(&normalized, PARAMETERS_PATH)?))
}

/// One tool the boundary removed (`_report_tool_isolation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Isolated {
    pub tool_name: String,
    pub reason_code: &'static str,
    pub detail: String,
}

fn isolated(tool_name: &str, reason_code: &'static str, detail: String) -> Isolated {
    let name = if tool_name.is_empty() {
        "unknown tool"
    } else {
        tool_name
    };
    Isolated {
        tool_name: name.chars().take(160).collect(),
        reason_code,
        detail: detail.chars().take(400).collect(),
    }
}

/// `_schema_name`: `str(name or '')` of the function (or legacy) envelope.
fn schema_name(tool: &Msg) -> Result<String> {
    let name = match tool.get("function") {
        Some(Value::Object(function)) => function.get("name"),
        _ => tool.get("name"),
    };
    match name {
        Some(Value::String(name)) => Ok(name.clone()),
        Some(value) if truthy(Some(value)) => {
            Err(Unsupported("non-string tool name".to_owned()).into())
        }
        _ => Ok(String::new()),
    }
}

/// `_project_decoded_result_schema`.
fn project_decoded_result_schema(keep: &mut Msg) -> Result<()> {
    let Some(declared) = keep.shift_remove("decoded_result_schema") else {
        return Ok(());
    };
    match declared {
        Value::Null => Ok(()),
        Value::Object(declared) => {
            let text = dumps_sorted_ascii(&Value::Object(declared));
            let function = keep["function"].as_object_mut().expect("function object");
            let description = function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            function.insert(
                "description".to_owned(),
                Value::String(format!(
                    "{description}\nSuccessful decoded JSON value (producer declaration; coverage/freshness unknown): {text}"
                )),
            );
            Ok(())
        }
        _ => Err(Unsupported("invalid decoded_result_schema".to_owned()).into()),
    }
}

// Canonical key order (`packages/tofu-core-rs/src/tools_catalog`): the same semantics must
// serialize to the same provider bytes regardless of producer insertion order.
const TOOL_KEY_ORDER: &[&str] = &[
    "type",
    "function",
    "name",
    "description",
    "input_schema",
    "parameters",
    "strict",
    "cache_control",
];
const FUNCTION_KEY_ORDER: &[&str] = &["name", "description", "parameters", "strict"];
const SCHEMA_ROOT_KEY_ORDER: &[&str] = &[
    "type",
    "description",
    "title",
    "properties",
    "required",
    "additionalProperties",
    "patternProperties",
    "items",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
];

fn ordered_keys(node: &Map<String, Value>, order: &[&str]) -> Vec<String> {
    let known: std::collections::HashSet<&str> = order.iter().copied().collect();
    let mut keys: Vec<String> = order
        .iter()
        .filter(|key| node.contains_key(**key))
        .map(|key| (*key).to_owned())
        .collect();
    let mut unknown: Vec<String> = node
        .keys()
        .filter(|key| !known.contains(key.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    keys.extend(unknown);
    keys
}

fn canonical_dict(node: &Map<String, Value>, order: &[&str]) -> Map<String, Value> {
    let keys = ordered_keys(node, order);
    if keys.iter().eq(node.keys()) {
        return node.clone();
    }
    let mut out = Map::with_capacity(node.len());
    for key in keys {
        out.insert(key.clone(), node[&key].clone());
    }
    out
}

fn canonical_schema(node: &Map<String, Value>) -> Map<String, Value> {
    canonical_dict(node, SCHEMA_ROOT_KEY_ORDER)
}

fn canonical_function(node: &Map<String, Value>) -> Map<String, Value> {
    let mut out = canonical_dict(node, FUNCTION_KEY_ORDER);
    if let Some(Value::Object(parameters)) = out.get("parameters").cloned() {
        out.insert(
            "parameters".to_owned(),
            Value::Object(canonical_schema(&parameters)),
        );
    }
    out
}

fn canonicalize_tool_definition(tool: &Map<String, Value>) -> Map<String, Value> {
    let mut out = canonical_dict(tool, TOOL_KEY_ORDER);
    if let Some(Value::Object(function)) = out.get("function").cloned() {
        out.insert(
            "function".to_owned(),
            Value::Object(canonical_function(&function)),
        );
    }
    for key in ["parameters", "input_schema"] {
        if let Some(Value::Object(schema)) = out.get(key).cloned() {
            out.insert(key.to_owned(), Value::Object(canonical_schema(&schema)));
        }
    }
    out
}

/// `sanitize_wire_tools`: the provider-compatible tools in order, plus every
/// tool the boundary dropped. Requests that reuse the task's settled rows keep
/// their previous bytes, so `canonicalize` is false on that path.
pub fn sanitize_wire_tools_with(
    tools: &[Value],
    model: &str,
    canonicalize: bool,
) -> Result<(Vec<Value>, Vec<Isolated>)> {
    let kimi = is_kimi(model);
    let mut out = Vec::with_capacity(tools.len());
    let mut dropped = Vec::new();
    let mut kept_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for tool in tools {
        let Value::Object(source) = tool else {
            dropped.push(isolated(
                "",
                "non_object_schema",
                format!("expected object, got {}", py_type(tool)),
            ));
            continue;
        };
        let name = schema_name(source)?;
        if name.is_empty() {
            dropped.push(isolated(
                "",
                "missing_tool_name",
                "tool schema has no function/name field".to_owned(),
            ));
            continue;
        }
        let Some(Value::Object(function)) = source.get("function") else {
            return Err(Unsupported("non-function tool".to_owned()).into());
        };
        let parameters = function.get("parameters");
        let mut keep = source.clone();
        let mut rebuilt = false;
        let error = match source_wire_tool_schema_error(parameters, kimi) {
            Some(error) => Some(error),
            None => match normalize_parameters(parameters, kimi) {
                Err(Fail::Core(error)) => return Err(error),
                Err(Fail::Schema(error)) => Some(error),
                Ok(projected) => {
                    if let Some(projected) = projected {
                        if Some(&projected) != parameters {
                            rebuilt = true;
                        }
                        keep["function"]
                            .as_object_mut()
                            .expect("function object")
                            .insert("parameters".to_owned(), projected);
                    }
                    wire_tool_schema_error(keep["function"].get("parameters"), kimi)
                }
            },
        };
        if let Some(error) = error {
            dropped.push(isolated(&name, "invalid_schema", error));
            continue;
        }
        if !kept_names.insert(name.clone()) {
            dropped.push(isolated(
                &name,
                "duplicate_name",
                "another entry already defines this provider name".to_owned(),
            ));
            continue;
        }
        let repaired_type = keep.get("type").and_then(Value::as_str) != Some("function");
        if repaired_type {
            keep.insert("type".to_owned(), json!("function"));
            rebuilt = true;
        }
        project_decoded_result_schema(&mut keep)?;
        // Settled rows keep their producer's key order; a projection or repair
        // is a plain rebuilt dict, which Python canonicalizes.
        if canonicalize || rebuilt {
            keep = canonicalize_tool_definition(&keep);
        }
        out.push(Value::Object(keep));
    }
    Ok((out, dropped))
}

pub fn sanitize_wire_tools(tools: &[Value], model: &str) -> Result<(Vec<Value>, Vec<Isolated>)> {
    sanitize_wire_tools_with(tools, model, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(schema: Value) -> Value {
        match project_root(schema.as_object().unwrap(), "$") {
            Ok(projected) => Value::Object(projected),
            Err(_) => panic!("root projection failed"),
        }
    }

    #[test]
    fn root_one_of_relaxes_to_a_plain_object() {
        let schema = json!({"additionalProperties": false, "oneOf": [{"required": ["a"]}, {"required": ["b"]}],
                            "properties": {"a": {"type": "string"}, "b": {"type": "string"}}, "type": "object"});
        assert_eq!(
            crate::pyjson::compact(&root(schema)),
            br#"{"type":"object","additionalProperties":false,"properties":{"a":{"type":"string"},"b":{"type":"string"}}}"#
        );
    }

    #[test]
    fn python_equality_merges_numbers_and_booleans() {
        assert!(py_eq(&json!(1), &json!(1.0)));
        assert!(py_eq(&json!(true), &json!(1)));
        assert!(!py_eq(&json!(true), &json!(2)));
        assert!(py_eq(&json!({"a": [1, 2.0]}), &json!({"a": [true, 2]})));
        assert_eq!(
            fromkeys(vec![json!(1), json!(true), json!(1.0)]).ok(),
            Some(vec![json!(1)])
        );
    }

    #[test]
    fn kimi_rejects_what_projection_cannot_repair() {
        let tools = [json!({"type": "function", "function": {"name": "t",
            "parameters": {"type": "object", "properties": {"p": {"type": 5}}}}})];
        let (kept, dropped) = sanitize_wire_tools(&tools, "kimi-k3").unwrap();
        assert!(kept.is_empty());
        assert_eq!(dropped[0].reason_code, "invalid_schema");
        assert_eq!(
            dropped[0].detail,
            "$.function.parameters.properties.p.type must be one MFJS type string"
        );
        let (kept, _) = sanitize_wire_tools(&tools, "glm-5.3").unwrap();
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn inline_schema_defs_expands_nested_arrays_anyof_siblings_and_escaped_pointers() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/order.json",
            "type": "object",
            "$defs": {
                "money/usd~v1": {
                    "type": "object",
                    "properties": {
                        "cents": {"type": "integer"},
                        "currency": {"type": "string", "enum": ["USD"]}
                    },
                    "required": ["cents"]
                },
                "item": {
                    "type": "object",
                    "properties": {
                        "sku": {"type": "string"},
                        "price": {"$ref": "#/$defs/money~1usd~0v1", "description": "Unit price"}
                    },
                    "required": ["sku", "price"]
                }
            },
            "definitions": {
                "note": {"type": "string"}
            },
            "properties": {
                "items": {
                    "type": "array",
                    "items": {"$ref": "#/$defs/item"}
                },
                "extra": {
                    "anyOf": [
                        {"$ref": "#/definitions/note"},
                        {"type": "null"}
                    ]
                },
                "definitions": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "User property legitimately named definitions"
                }
            },
            "required": ["items"]
        });

        let compiled = inline_schema_defs(&schema);
        assert!(compiled.get("$defs").is_none());
        assert!(compiled.get("definitions").is_none());
        assert!(compiled.get("$schema").is_none());
        assert!(compiled.get("$id").is_none());
        assert!(!has_schema_defs_or_refs(&compiled));
        assert_eq!(
            compiled["properties"]["items"]["items"]["properties"]["price"]["properties"]["cents"]
                ["type"],
            json!("integer")
        );
        assert_eq!(
            compiled["properties"]["items"]["items"]["properties"]["price"]["description"],
            json!("Unit price")
        );
        assert_eq!(
            compiled["properties"]["extra"]["anyOf"][0]["type"],
            json!("string")
        );
        // Legitimate user property named `definitions` under `properties` must be preserved!
        assert_eq!(
            compiled["properties"]["definitions"]["type"],
            json!("array")
        );
    }

    #[test]
    fn inline_schema_defs_breaks_direct_mutual_and_root_cycles_without_emitting_defs() {
        let recursive = json!({
            "type": "object",
            "$defs": {
                "tree": {
                    "type": ["object", "null"],
                    "properties": {
                        "value": {"type": "string"},
                        "children": {
                            "type": "array",
                            "items": {"$ref": "#/$defs/tree"}
                        }
                    }
                },
                "a": {
                    "type": "object",
                    "properties": {"b": {"$ref": "#/$defs/b"}}
                },
                "b": {
                    "type": "object",
                    "properties": {"a": {"$ref": "#/$defs/a"}}
                }
            },
            "properties": {
                "root": {"$ref": "#/$defs/tree"},
                "mutual": {"$ref": "#/$defs/a"},
                "self_ref": {"$ref": "#"}
            },
            "required": ["root"]
        });

        for model in ["gpt-5.5", "kimi-k3", "glm-5.3", "claude-opus-4.8"] {
            let tools = [json!({
                "type": "function",
                "function": {
                    "name": "recursive_tool",
                    "description": "Tests recursion",
                    "parameters": recursive.clone()
                }
            })];
            let (kept, dropped) = sanitize_wire_tools(&tools, model).unwrap();
            assert!(dropped.is_empty(), "model={model} dropped={dropped:?}");
            assert_eq!(kept.len(), 1);
            let params = &kept[0]["function"]["parameters"];
            assert!(params.get("$defs").is_none(), "model={model}: {params}");
            assert!(
                !has_schema_defs_or_refs(params),
                "model={model} still has $defs/$ref: {params}"
            );
            let raw = serde_json::to_string(params).unwrap();
            assert!(!raw.contains("\"$defs\""), "model={model}: {raw}");
            assert!(!raw.contains("\"$ref\""), "model={model}: {raw}");
        }

        let rf = json!({
            "type": "json_schema",
            "json_schema": {
                "name": "tree_out",
                "strict": true,
                "schema": recursive
            }
        });
        let sanitized_rf = sanitize_response_format(&rf);
        let out_schema = &sanitized_rf["json_schema"]["schema"];
        assert!(out_schema.get("$defs").is_none());
        assert!(!has_schema_defs_or_refs(out_schema));
        let raw_rf = serde_json::to_string(out_schema).unwrap();
        assert!(!raw_rf.contains("\"$defs\""));
        assert!(!raw_rf.contains("\"$ref\""));
    }

    #[test]
    fn diamond_dag_billion_laughs_and_deep_nesting_stay_bounded_without_refs() {
        // 25-level binary diamond DAG: naive inlining expands 2^25 (~33.5M) nodes.
        let mut defs = Map::new();
        defs.insert("d25".into(), json!({"type": "string"}));
        for level in (0..25).rev() {
            let next = format!("#/$defs/d{}", level + 1);
            defs.insert(
                format!("d{level}"),
                json!({
                    "type": "object",
                    "properties": {
                        "left": {"$ref": next},
                        "right": {"$ref": next}
                    }
                }),
            );
        }
        let diamond = json!({
            "type": "object",
            "$defs": defs,
            "properties": {
                "root": {"$ref": "#/$defs/d0"}
            }
        });
        let inlined = inline_schema_defs(&diamond);
        assert!(!has_schema_defs_or_refs(&inlined));
        let encoded = serde_json::to_string(&inlined).unwrap();
        assert!(!encoded.contains("\"$defs\""));
        assert!(!encoded.contains("\"$ref\""));

        // Deep nesting beyond MAX_SCHEMA_DEPTH terminates cleanly in normalizer & validators.
        let mut deep = json!({"type": "string"});
        for _ in 0..(MAX_SCHEMA_DEPTH + 10) {
            deep = json!({"type": "object", "properties": {"next": deep}});
        }
        let deep_map = deep.as_object().unwrap();
        assert!(normalize_applicators(deep_map, "$").is_err());
        assert!(mfjs_error(&deep, "$", true)
            .is_some_and(|e| e.contains("maximum schema nesting depth")));
        assert!(required_property_error(deep_map, "$", &[])
            .is_some_and(|e| e.contains("maximum schema nesting depth")));
    }
}
