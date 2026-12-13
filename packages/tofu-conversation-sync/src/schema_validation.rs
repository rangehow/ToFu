//! OpenAPI / JSON-Schema compiler and diagnostic validator for conversation-sync,
//! ported from `packages/tofu-conversation-sync/src` and
//! `packages/tofu-conversation-sync/src`.
//!
//! Supports named `$ref` recursion, O(1) tagged `oneOf` dispatch, `anyOf`,
//! `const`, `enum`, Unicode scalar-value string length bounds, compiled regex
//! `pattern` matching, strict JSON value equality without `bool == int`
//! coercion, arbitrary-precision integer sentinels, and IEEE-754 non-finite
//! float sentinels.

use std::collections::{HashMap, HashSet};

use regex::Regex;
use serde_json::{Map, Value};

const SCHEMA_REF_PREFIX: &str = "#/components/schemas/";
const SENTINEL_NONFINITE: &str = "$__tofu_nonfinite__";
const SENTINEL_BIGINT: &str = "$__tofu_int__";
const SENTINEL_NONJSON: &str = "$__tofu_nonjson__";

#[derive(Clone, Debug)]
enum ParsedNumber {
    Int(i128),
    BigIntStr(String),
    Float(f64),
}

fn as_sentinel_number(v: &Value) -> Option<ParsedNumber> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(ParsedNumber::Int(i as i128))
            } else if let Some(u) = n.as_u64() {
                Some(ParsedNumber::Int(u as i128))
            } else {
                n.as_f64().map(ParsedNumber::Float)
            }
        }
        Value::Object(map) if map.len() == 1 => {
            if let Some(Value::String(tag)) = map.get(SENTINEL_NONFINITE) {
                match tag.as_str() {
                    "nan" => Some(ParsedNumber::Float(f64::NAN)),
                    "inf" => Some(ParsedNumber::Float(f64::INFINITY)),
                    "-inf" => Some(ParsedNumber::Float(f64::NEG_INFINITY)),
                    _ => None,
                }
            } else if let Some(Value::String(s)) = map.get(SENTINEL_BIGINT) {
                if let Ok(i) = s.parse::<i128>() {
                    Some(ParsedNumber::Int(i))
                } else {
                    Some(ParsedNumber::BigIntStr(s.clone()))
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_sentinel_object(v: &Value) -> bool {
    let Some(map) = v.as_object() else {
        return false;
    };
    map.len() == 1
        && (map.contains_key(SENTINEL_NONFINITE)
            || map.contains_key(SENTINEL_BIGINT)
            || map.contains_key(SENTINEL_NONJSON))
}

fn is_integer_value(v: &Value) -> Option<ParsedNumber> {
    match as_sentinel_number(v)? {
        n @ (ParsedNumber::Int(_) | ParsedNumber::BigIntStr(_)) => Some(n),
        ParsedNumber::Float(_) => None,
    }
}

/// Compare two decimal integer strings (optional leading '-').
fn cmp_decimal_strings(a: &str, b: &str) -> std::cmp::Ordering {
    let (a_neg, a_digits) = a.strip_prefix('-').map_or((false, a), |rest| (true, rest));
    let (b_neg, b_digits) = b.strip_prefix('-').map_or((false, b), |rest| (true, rest));
    let a_trim = a_digits.trim_start_matches('0');
    let b_trim = b_digits.trim_start_matches('0');
    let a_zero = a_trim.is_empty();
    let b_zero = b_trim.is_empty();
    if a_zero && b_zero {
        return std::cmp::Ordering::Equal;
    }
    match (a_neg && !a_zero, b_neg && !b_zero) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => a_trim
            .len()
            .cmp(&b_trim.len())
            .then_with(|| a_trim.cmp(b_trim)),
        (true, true) => b_trim
            .len()
            .cmp(&a_trim.len())
            .then_with(|| b_trim.cmp(a_trim)),
    }
}

fn parsed_lt(left: &ParsedNumber, right: &ParsedNumber) -> bool {
    match (left, right) {
        (ParsedNumber::Int(a), ParsedNumber::Int(b)) => a < b,
        (ParsedNumber::Float(a), ParsedNumber::Float(b)) => a < b,
        (ParsedNumber::Int(a), ParsedNumber::Float(b)) => {
            if b.is_nan() {
                false
            } else if b.is_infinite() {
                b.is_sign_positive()
            } else {
                (*a as f64) < *b
            }
        }
        (ParsedNumber::Float(a), ParsedNumber::Int(b)) => {
            if a.is_nan() {
                false
            } else if a.is_infinite() {
                a.is_sign_negative()
            } else {
                *a < (*b as f64)
            }
        }
        (ParsedNumber::BigIntStr(a), ParsedNumber::BigIntStr(b)) => {
            cmp_decimal_strings(a, b).is_lt()
        }
        (ParsedNumber::BigIntStr(a), ParsedNumber::Int(b)) => {
            cmp_decimal_strings(a, &b.to_string()).is_lt()
        }
        (ParsedNumber::Int(a), ParsedNumber::BigIntStr(b)) => {
            cmp_decimal_strings(&a.to_string(), b).is_lt()
        }
        (ParsedNumber::BigIntStr(a), ParsedNumber::Float(b)) => {
            if b.is_nan() {
                false
            } else if b.is_infinite() {
                b.is_sign_positive()
            } else {
                a.parse::<f64>().unwrap_or(f64::INFINITY) < *b
            }
        }
        (ParsedNumber::Float(a), ParsedNumber::BigIntStr(b)) => {
            if a.is_nan() {
                false
            } else if a.is_infinite() {
                a.is_sign_negative()
            } else {
                *a < b.parse::<f64>().unwrap_or(f64::INFINITY)
            }
        }
    }
}

fn parsed_eq(left: &ParsedNumber, right: &ParsedNumber) -> bool {
    match (left, right) {
        (ParsedNumber::Int(a), ParsedNumber::Int(b)) => a == b,
        (ParsedNumber::Float(a), ParsedNumber::Float(b)) => a == b,
        (ParsedNumber::Int(a), ParsedNumber::Float(b))
        | (ParsedNumber::Float(b), ParsedNumber::Int(a)) => {
            b.is_finite() && b.fract() == 0.0 && (*a as f64) == *b
        }
        (ParsedNumber::BigIntStr(a), ParsedNumber::BigIntStr(b)) => {
            cmp_decimal_strings(a, b).is_eq()
        }
        (ParsedNumber::BigIntStr(a), ParsedNumber::Int(b))
        | (ParsedNumber::Int(b), ParsedNumber::BigIntStr(a)) => {
            cmp_decimal_strings(a, &b.to_string()).is_eq()
        }
        (ParsedNumber::BigIntStr(a), ParsedNumber::Float(b))
        | (ParsedNumber::Float(b), ParsedNumber::BigIntStr(a)) => {
            b.is_finite() && b.fract() == 0.0 && a.parse::<f64>().ok() == Some(*b)
        }
    }
}

/// Compare JSON values without Python's `True == 1` coercion.
pub fn json_values_equal(left: &Value, right: &Value) -> bool {
    if is_sentinel_object(left) || is_sentinel_object(right) {
        if let (Some(ln), Some(rn)) = (as_sentinel_number(left), as_sentinel_number(right)) {
            return parsed_eq(&ln, &rn);
        }
        return false;
    }
    match (left, right) {
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Null, Value::Null) => true,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(_), Value::Number(_)) => {
            match (as_sentinel_number(left), as_sentinel_number(right)) {
                (Some(a), Some(b)) => parsed_eq(&a, &b),
                _ => false,
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| json_values_equal(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|rv| json_values_equal(v, rv)))
        }
        _ => false,
    }
}

#[derive(Clone, Debug)]
enum CompiledNode {
    AcceptAll,
    RejectAll,
    Ref(String),
    TaggedOneOf {
        tag_field: String,
        branches: HashMap<String, CompiledNode>,
    },
    OneOf(Vec<CompiledNode>),
    AnyOf(Vec<CompiledNode>),
    Constrained {
        const_val: Option<Value>,
        enum_vals: Option<Vec<Value>>,
        typed: TypedNode,
    },
}

#[derive(Clone, Debug)]
enum TypedNode {
    Any,
    Null,
    Bool,
    String {
        min_length: Option<usize>,
        max_length: Option<usize>,
        pattern: Option<Result<Regex, ()>>,
    },
    Number {
        integer: bool,
        minimum: Option<ParsedNumber>,
        maximum: Option<ParsedNumber>,
    },
    Array {
        max_items: Option<usize>,
        items: Box<CompiledNode>,
    },
    Object {
        min_properties: Option<usize>,
        max_properties: Option<usize>,
        property_names: Option<Box<CompiledNode>>,
        required: Vec<String>,
        properties: HashMap<String, CompiledNode>,
        additional: AdditionalProps,
    },
}

#[derive(Clone, Debug)]
enum AdditionalProps {
    Allow,
    Reject,
    Schema(Box<CompiledNode>),
}

#[derive(Clone, Debug)]
pub struct CompiledSchemaSet {
    raw: HashMap<String, Value>,
    compiled: HashMap<String, CompiledNode>,
    regex_cache: HashMap<String, Result<Regex, ()>>,
}

impl CompiledSchemaSet {
    pub fn compile(schemas: &Map<String, Value>) -> Self {
        let mut raw = HashMap::with_capacity(schemas.len());
        for (name, val) in schemas {
            raw.insert(name.clone(), val.clone());
        }
        let mut state = CompileState::default();
        let mut compiled = HashMap::with_capacity(raw.len());
        let names: Vec<String> = raw.keys().cloned().collect();
        for name in names {
            let Some(schema) = raw.get(&name) else {
                continue;
            };
            let node = compile_node(schema, &raw, &mut state, 0);
            compiled.insert(name, node);
        }
        Self {
            raw,
            compiled,
            regex_cache: state.regex_cache,
        }
    }

    pub fn has_schema(&self, name: &str) -> bool {
        self.raw.contains_key(name)
    }

    pub fn check(&self, schema_name: &str, value: &Value) -> Result<bool, String> {
        let node = self
            .compiled
            .get(schema_name)
            .ok_or_else(|| "schema is not registered".to_owned())?;
        Ok(eval_node(node, value, &self.compiled))
    }

    pub fn validate(
        &self,
        schema_name: &str,
        value: &Value,
        path: &str,
    ) -> Result<Vec<String>, String> {
        let schema = self
            .raw
            .get(schema_name)
            .ok_or_else(|| "schema is not registered".to_owned())?;
        Ok(validate_value_with_cache(
            schema,
            value,
            path,
            &self.raw,
            &self.regex_cache,
        ))
    }

    pub fn validate_inline(&self, schema: &Value, value: &Value, path: &str) -> Vec<String> {
        validate_value_with_cache(schema, value, path, &self.raw, &self.regex_cache)
    }

    pub fn decode(&self, schema_name: &str, value: &Value) -> Result<(), Vec<String>> {
        let Some(node) = self.compiled.get(schema_name) else {
            return Err(vec!["schema is not registered".to_owned()]);
        };
        if eval_node(node, value, &self.compiled) {
            return Ok(());
        }
        let schema = &self.raw[schema_name];
        let violations =
            validate_value_with_cache(schema, value, "$", &self.raw, &self.regex_cache);
        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
    }
}

fn object_variant<'a>(
    mut schema: &'a Value,
    raw: &'a HashMap<String, Value>,
) -> Option<&'a Map<String, Value>> {
    let mut seen_refs: HashSet<&str> = HashSet::new();
    while let Some(obj) = schema.as_object() {
        if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
            let target_name = reference.strip_prefix(SCHEMA_REF_PREFIX)?;
            if !seen_refs.insert(target_name) {
                return None;
            }
            schema = raw.get(target_name)?;
            continue;
        }
        if obj.contains_key("oneOf") || obj.contains_key("anyOf") {
            return None;
        }
        let kind = obj.get("type").and_then(Value::as_str);
        if kind == Some("object") || (kind.is_none() && obj.contains_key("properties")) {
            return Some(obj);
        }
        return None;
    }
    None
}

fn try_compile_tagged_one_of(
    variants: &[Value],
    checks: &[CompiledNode],
    raw: &HashMap<String, Value>,
) -> Option<CompiledNode> {
    if variants.is_empty() {
        return None;
    }
    let mut objects = Vec::with_capacity(variants.len());
    for item in variants {
        objects.push(object_variant(item, raw)?);
    }
    let first = objects[0];
    let first_required = first.get("required").and_then(Value::as_array)?;
    for req_val in first_required {
        let Some(field) = req_val.as_str() else {
            continue;
        };
        let mut branches: HashMap<String, CompiledNode> = HashMap::new();
        let mut ok = true;
        for (schema, check) in objects.iter().zip(checks.iter()) {
            let is_req = schema
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(field)));
            let tag_schema = schema
                .get("properties")
                .and_then(Value::as_object)
                .and_then(|props| props.get(field))
                .and_then(Value::as_object);
            let tag = tag_schema
                .and_then(|ts| ts.get("const"))
                .and_then(Value::as_str);
            let has_sibling_union_or_ref = tag_schema.is_some_and(|ts| {
                ts.contains_key("$ref") || ts.contains_key("oneOf") || ts.contains_key("anyOf")
            });
            if !is_req
                || tag.is_none()
                || has_sibling_union_or_ref
                || branches.contains_key(tag.unwrap())
            {
                ok = false;
                break;
            }
            branches.insert(tag.unwrap().to_owned(), check.clone());
        }
        if ok {
            return Some(CompiledNode::TaggedOneOf {
                tag_field: field.to_owned(),
                branches,
            });
        }
    }
    None
}

/// Maximum inline schema nesting depth accepted from a contract document.
///
/// Compilation and evaluation recursion follow the document, so an unbounded
/// document would exhaust the stack — an abort, not a catchable panic. Real
/// OpenAPI documents nest a handful of levels, so 64 leaves ample headroom over
/// the depth serde_json itself accepts.
const MAX_SCHEMA_DEPTH: usize = 64;

/// Mutable compilation state shared by every node of one document.
#[derive(Default)]
struct CompileState {
    regex_cache: HashMap<String, Result<Regex, ()>>,
}

fn compile_node(
    schema_value: &Value,
    raw: &HashMap<String, Value>,
    state: &mut CompileState,
    depth: usize,
) -> CompiledNode {
    let Some(schema) = schema_value.as_object() else {
        return CompiledNode::AcceptAll;
    };
    if depth > MAX_SCHEMA_DEPTH {
        return CompiledNode::RejectAll;
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let Some(target_name) = reference.strip_prefix(SCHEMA_REF_PREFIX) else {
            return CompiledNode::RejectAll;
        };
        if !raw.contains_key(target_name) {
            return CompiledNode::RejectAll;
        }
        // A reference stays a reference. Expanding it here duplicates the
        // target once per occurrence, so a few kilobytes of `anyOf` fan-out
        // compiles into an exponential tree, and a long `$ref` chain recurses
        // once per link. Evaluation resolves the name against the compiled root
        // table, where a cycle is refused instead of followed forever.
        return CompiledNode::Ref(target_name.to_owned());
    }
    if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
        let checks: Vec<CompiledNode> = variants
            .iter()
            .map(|v| compile_node(v, raw, state, depth + 1))
            .collect();
        if let Some(tagged) = try_compile_tagged_one_of(variants, &checks, raw) {
            return tagged;
        }
        return CompiledNode::OneOf(checks);
    }
    if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        let checks: Vec<CompiledNode> = variants
            .iter()
            .map(|v| compile_node(v, raw, state, depth + 1))
            .collect();
        return CompiledNode::AnyOf(checks);
    }

    let const_val = schema.get("const").cloned();
    let enum_vals = schema.get("enum").and_then(Value::as_array).cloned();
    let typed = compile_typed(schema, raw, state, depth);

    CompiledNode::Constrained {
        const_val,
        enum_vals,
        typed,
    }
}

fn compile_typed(
    schema: &Map<String, Value>,
    raw: &HashMap<String, Value>,
    state: &mut CompileState,
    depth: usize,
) -> TypedNode {
    let kind = schema.get("type").and_then(Value::as_str);
    match kind {
        Some("null") => TypedNode::Null,
        Some("boolean") => TypedNode::Bool,
        Some("string") => {
            let min_length = schema
                .get("minLength")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let max_length = schema
                .get("maxLength")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let pattern = schema.get("pattern").and_then(Value::as_str).map(|pat| {
                state
                    .regex_cache
                    .entry(pat.to_owned())
                    .or_insert_with(|| Regex::new(pat).map_err(|_| ()))
                    .clone()
            });
            TypedNode::String {
                min_length,
                max_length,
                pattern,
            }
        }
        Some("integer") | Some("number") => {
            let minimum = schema.get("minimum").and_then(as_sentinel_number);
            let maximum = schema.get("maximum").and_then(as_sentinel_number);
            TypedNode::Number {
                integer: kind == Some("integer"),
                minimum,
                maximum,
            }
        }
        Some("array") => {
            let max_items = schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let items = schema
                .get("items")
                .map(|s| compile_node(s, raw, state, depth + 1))
                .unwrap_or(CompiledNode::AcceptAll);
            TypedNode::Array {
                max_items,
                items: Box::new(items),
            }
        }
        Some("object") => compile_object(schema, raw, state, depth),
        None if schema.contains_key("properties") => compile_object(schema, raw, state, depth),
        _ => TypedNode::Any,
    }
}

fn compile_object(
    schema: &Map<String, Value>,
    raw: &HashMap<String, Value>,
    state: &mut CompileState,
    depth: usize,
) -> TypedNode {
    let min_properties = schema
        .get("minProperties")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let max_properties = schema
        .get("maxProperties")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let property_names = schema
        .get("propertyNames")
        .filter(|v| v.is_object())
        .map(|s| Box::new(compile_node(s, raw, state, depth + 1)));
    let required: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut properties = HashMap::new();
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (k, child) in props {
            properties.insert(k.clone(), compile_node(child, raw, state, depth + 1));
        }
    }
    let additional = match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => AdditionalProps::Reject,
        Some(v) if v.is_object() => {
            AdditionalProps::Schema(Box::new(compile_node(v, raw, state, depth + 1)))
        }
        _ => AdditionalProps::Allow,
    };
    TypedNode::Object {
        min_properties,
        max_properties,
        property_names,
        required,
        properties,
        additional,
    }
}

/// Maximum `$ref` expansion depth during evaluation.
const MAX_REF_EVAL_DEPTH: usize = 256;

/// Per-evaluation state: the active `$ref` chain, the verdict cache and the
/// values that are stack temporaries (and therefore cannot be used as cache
/// keys).
#[derive(Default)]
struct EvalCtx {
    active: Vec<(*const CompiledNode, *const Value)>,
    memo: HashMap<(*const CompiledNode, *const Value), bool>,
    unstable: Vec<*const Value>,
    cycle_hits: usize,
}

fn eval_node(node: &CompiledNode, value: &Value, roots: &HashMap<String, CompiledNode>) -> bool {
    let mut ctx = EvalCtx::default();
    eval_node_guarded(node, value, roots, &mut ctx)
}

/// Evaluate one node, reusing the verdict already computed for the same
/// (node, value) pair.
///
/// A document may repeat one `$ref` under an `anyOf`/`oneOf` tree, which makes a
/// naive walk exponential in the document size. The cache keeps a hostile or
/// merely redundant document linear.
fn eval_node_guarded(
    node: &CompiledNode,
    value: &Value,
    roots: &HashMap<String, CompiledNode>,
    ctx: &mut EvalCtx,
) -> bool {
    let value_ptr = value as *const Value;
    let key = (node as *const CompiledNode, value_ptr);
    let stable = !ctx.unstable.contains(&value_ptr);
    if stable {
        if let Some(verdict) = ctx.memo.get(&key) {
            return *verdict;
        }
    }
    let cycle_hits_before = ctx.cycle_hits;
    let verdict = eval_node_body(node, value, roots, ctx);
    // A verdict reached while a `$ref` re-entry was rejected depends on the
    // path taken to get here, so only context-independent verdicts are cached.
    if stable && ctx.cycle_hits == cycle_hits_before {
        ctx.memo.insert(key, verdict);
    }
    verdict
}

/// Evaluate a compiled node against a value.
///
/// A schema may legitimately reference itself (`Node.next -> Node`); that
/// recursion terminates because each step descends into the value. A `$ref`
/// cycle that never consumes the value does not terminate, so re-entering the
/// same (node, value) pair is a rejection here instead of unbounded recursion
/// that aborts the process.
fn eval_node_body(
    node: &CompiledNode,
    value: &Value,
    roots: &HashMap<String, CompiledNode>,
    ctx: &mut EvalCtx,
) -> bool {
    match node {
        CompiledNode::AcceptAll => true,
        CompiledNode::RejectAll => false,
        CompiledNode::Ref(name) => {
            let key = (node as *const CompiledNode, value as *const Value);
            if ctx.active.len() >= MAX_REF_EVAL_DEPTH || ctx.active.contains(&key) {
                ctx.cycle_hits += 1;
                return false;
            }
            let Some(target) = roots.get(name) else {
                return false;
            };
            ctx.active.push(key);
            let verdict = eval_node_guarded(target, value, roots, ctx);
            ctx.active.pop();
            verdict
        }
        CompiledNode::TaggedOneOf {
            tag_field,
            branches,
        } => {
            if is_sentinel_object(value) {
                return false;
            }
            let Some(obj) = value.as_object() else {
                return false;
            };
            let Some(tag) = obj.get(tag_field).and_then(Value::as_str) else {
                return false;
            };
            branches
                .get(tag)
                .is_some_and(|branch| eval_node_guarded(branch, value, roots, ctx))
        }
        CompiledNode::OneOf(variants) => {
            let mut matches = 0usize;
            for v in variants {
                if eval_node_guarded(v, value, roots, ctx) {
                    matches += 1;
                    if matches > 1 {
                        return false;
                    }
                }
            }
            matches == 1
        }
        CompiledNode::AnyOf(variants) => variants
            .iter()
            .any(|v| eval_node_guarded(v, value, roots, ctx)),
        CompiledNode::Constrained {
            const_val,
            enum_vals,
            typed,
        } => {
            if let Some(expected) = const_val {
                if !json_values_equal(value, expected) {
                    return false;
                }
            }
            if let Some(choices) = enum_vals {
                if !choices.iter().any(|c| json_values_equal(value, c)) {
                    return false;
                }
            }
            eval_typed(typed, value, roots, ctx)
        }
    }
}

fn eval_typed(
    typed: &TypedNode,
    value: &Value,
    roots: &HashMap<String, CompiledNode>,
    ctx: &mut EvalCtx,
) -> bool {
    match typed {
        TypedNode::Any => true,
        TypedNode::Null => value.is_null(),
        TypedNode::Bool => value.is_boolean(),
        TypedNode::String {
            min_length,
            max_length,
            pattern,
        } => {
            let Some(s) = value.as_str() else {
                return false;
            };
            if min_length.is_some() || max_length.is_some() {
                let len = s.chars().count();
                if let Some(min) = min_length {
                    if len < *min {
                        return false;
                    }
                }
                if let Some(max) = max_length {
                    if len > *max {
                        return false;
                    }
                }
            }
            if let Some(pat) = pattern {
                match pat {
                    Ok(re) => {
                        if !re.is_match(s) {
                            return false;
                        }
                    }
                    Err(()) => return false,
                }
            }
            true
        }
        TypedNode::Number {
            integer,
            minimum,
            maximum,
        } => {
            let parsed = if *integer {
                is_integer_value(value)
            } else {
                as_sentinel_number(value)
            };
            let Some(num) = parsed else {
                return false;
            };
            if let Some(min) = minimum {
                if parsed_lt(&num, min) {
                    return false;
                }
            }
            if let Some(max) = maximum {
                if parsed_lt(max, &num) {
                    return false;
                }
            }
            true
        }
        TypedNode::Array { max_items, items } => {
            let Some(arr) = value.as_array() else {
                return false;
            };
            if let Some(max) = max_items {
                if arr.len() > *max {
                    return false;
                }
            }
            arr.iter()
                .all(|item| eval_node_guarded(items, item, roots, ctx))
        }
        TypedNode::Object {
            min_properties,
            max_properties,
            property_names,
            required,
            properties,
            additional,
        } => {
            if is_sentinel_object(value) {
                return false;
            }
            let Some(obj) = value.as_object() else {
                return false;
            };
            if let Some(min) = min_properties {
                if obj.len() < *min {
                    return false;
                }
            }
            if let Some(max) = max_properties {
                if obj.len() > *max {
                    return false;
                }
            }
            for req in required {
                if !obj.contains_key(req) {
                    return false;
                }
            }
            if let Some(pn) = property_names {
                for key in obj.keys() {
                    // The property name lives in a stack temporary whose address is reused
                    // by the next iteration, so it must not be used as a cache key.
                    let name_value = Value::String(key.clone());
                    ctx.unstable.push(&name_value as *const Value);
                    let name_ok = eval_node_guarded(pn, &name_value, roots, ctx);
                    ctx.unstable.pop();
                    if !name_ok {
                        return false;
                    }
                }
            }
            match additional {
                AdditionalProps::Reject => {
                    for (k, v) in obj {
                        let Some(child) = properties.get(k) else {
                            return false;
                        };
                        if !eval_node_guarded(child, v, roots, ctx) {
                            return false;
                        }
                    }
                    // `AdditionalProps::Schema`
                }
                AdditionalProps::Schema(add) => {
                    for (k, v) in obj {
                        let child = properties.get(k).unwrap_or(add);
                        if !eval_node_guarded(child, v, roots, ctx) {
                            return false;
                        }
                    }
                }
                AdditionalProps::Allow => {
                    for (k, v) in obj {
                        if let Some(child) = properties.get(k) {
                            if !eval_node_guarded(child, v, roots, ctx) {
                                return false;
                            }
                        }
                    }
                }
            }
            true
        }
    }
}

/// Bound on diagnostic evaluation steps for one `validate` call. A contract
/// document may repeat one `$ref` under an `anyOf`/`oneOf` tree; without a bound
/// a few kilobytes of schema would keep a request busy indefinitely.
const MAX_VALIDATE_STEPS: usize = 100_000;

#[derive(Default)]
struct DiagCtx {
    /// Named schemas currently being resolved together with the value under
    /// them, so a `$ref` cycle is reported instead of followed forever.
    active: Vec<(String, *const Value)>,
    steps: usize,
}

fn validate_value_with_cache(
    schema_value: &Value,
    value: &Value,
    path: &str,
    raw: &HashMap<String, Value>,
    regex_cache: &HashMap<String, Result<Regex, ()>>,
) -> Vec<String> {
    let mut ctx = DiagCtx::default();
    validate_value_inner(schema_value, value, path, raw, regex_cache, &mut ctx)
}

fn validate_value_inner(
    schema_value: &Value,
    value: &Value,
    path: &str,
    raw: &HashMap<String, Value>,
    regex_cache: &HashMap<String, Result<Regex, ()>>,
    ctx: &mut DiagCtx,
) -> Vec<String> {
    ctx.steps += 1;
    if ctx.steps > MAX_VALIDATE_STEPS {
        return vec![format!("{path}: schema evaluation budget exhausted")];
    }
    let Some(schema) = schema_value.as_object() else {
        return Vec::new();
    };
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let Some(target_name) = reference.strip_prefix(SCHEMA_REF_PREFIX) else {
            return vec![format!("{path}: unsupported schema reference")];
        };
        let key = (target_name.to_owned(), value as *const Value);
        if ctx.active.contains(&key) || ctx.active.len() >= MAX_REF_EVAL_DEPTH {
            return vec![format!("{path}: schema reference cycle")];
        }
        let Some(target) = raw.get(target_name) else {
            return vec![format!("{path}: unknown schema reference")];
        };
        ctx.active.push(key);
        let errors = validate_value_inner(target, value, path, raw, regex_cache, ctx);
        ctx.active.pop();
        return errors;
    }
    if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
        let matches = variants
            .iter()
            .filter(|item| {
                validate_value_inner(item, value, path, raw, regex_cache, ctx).is_empty()
            })
            .count();
        return if matches == 1 {
            Vec::new()
        } else {
            vec![format!("{path}: expected exactly one variant")]
        };
    }
    if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        let matched = variants
            .iter()
            .any(|item| validate_value_inner(item, value, path, raw, regex_cache, ctx).is_empty());
        return if matched {
            Vec::new()
        } else {
            vec![format!("{path}: expected a declared variant")]
        };
    }
    if let Some(expected) = schema.get("const") {
        if !json_values_equal(value, expected) {
            return vec![format!("{path}: unexpected constant value")];
        }
    }
    if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
        if !choices.iter().any(|c| json_values_equal(value, c)) {
            return vec![format!("{path}: value is outside the declared vocabulary")];
        }
    }

    let kind = schema.get("type").and_then(Value::as_str);
    match kind {
        Some("null") => {
            if value.is_null() {
                Vec::new()
            } else {
                vec![format!("{path}: expected null")]
            }
        }
        Some("string") => {
            let Some(s) = value.as_str() else {
                return vec![format!("{path}: expected string")];
            };
            if let Some(min_len) = schema.get("minLength").and_then(Value::as_u64) {
                if s.chars().count() < min_len as usize {
                    return vec![format!("{path}: string is too short")];
                }
            }
            if let Some(max_len) = schema.get("maxLength").and_then(Value::as_u64) {
                if s.chars().count() > max_len as usize {
                    return vec![format!("{path}: string is too long")];
                }
            }
            if let Some(pat) = schema.get("pattern").and_then(Value::as_str) {
                let re_res = match regex_cache.get(pat) {
                    Some(cached) => cached.as_ref().ok().cloned(),
                    None => Regex::new(pat).ok(),
                };
                match re_res {
                    None => return vec![format!("{path}: contract has an invalid string pattern")],
                    Some(re) => {
                        if !re.is_match(s) {
                            return vec![format!(
                                "{path}: string does not match the declared pattern"
                            )];
                        }
                    }
                }
            }
            Vec::new()
        }
        Some("integer") | Some("number") => {
            let integer = kind == Some("integer");
            let parsed = if integer {
                is_integer_value(value)
            } else {
                as_sentinel_number(value)
            };
            let Some(num) = parsed else {
                return vec![format!("{path}: expected {}", kind.unwrap())];
            };
            if let Some(min) = schema.get("minimum").and_then(as_sentinel_number) {
                if parsed_lt(&num, &min) {
                    return vec![format!("{path}: number is below minimum")];
                }
            }
            if let Some(max) = schema.get("maximum").and_then(as_sentinel_number) {
                if parsed_lt(&max, &num) {
                    return vec![format!("{path}: number is above maximum")];
                }
            }
            Vec::new()
        }
        Some("boolean") => {
            if value.is_boolean() {
                Vec::new()
            } else {
                vec![format!("{path}: expected boolean")]
            }
        }
        Some("array") => {
            let Some(arr) = value.as_array() else {
                return vec![format!("{path}: expected array")];
            };
            if let Some(max_items) = schema.get("maxItems").and_then(Value::as_u64) {
                if arr.len() > max_items as usize {
                    return vec![format!("{path}: array is too large")];
                }
            }
            let item_schema = schema.get("items").unwrap_or(&Value::Null);
            let mut errors = Vec::new();
            for (index, item) in arr.iter().enumerate() {
                errors.extend(validate_value_inner(
                    item_schema,
                    item,
                    &format!("{path}[{index}]"),
                    raw,
                    regex_cache,
                    ctx,
                ));
            }
            errors
        }
        Some("object") => validate_object_diag(schema, value, path, raw, regex_cache, ctx),
        None if schema.contains_key("properties") => {
            validate_object_diag(schema, value, path, raw, regex_cache, ctx)
        }
        _ => Vec::new(),
    }
}

fn validate_object_diag(
    schema: &Map<String, Value>,
    value: &Value,
    path: &str,
    raw: &HashMap<String, Value>,
    regex_cache: &HashMap<String, Result<Regex, ()>>,
    ctx: &mut DiagCtx,
) -> Vec<String> {
    if is_sentinel_object(value) {
        return vec![format!("{path}: expected object")];
    }
    let Some(obj) = value.as_object() else {
        return vec![format!("{path}: expected object")];
    };
    let empty_props = Map::new();
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty_props);
    let mut errors = Vec::new();
    if let Some(min_props) = schema.get("minProperties").and_then(Value::as_u64) {
        if obj.len() < min_props as usize {
            errors.push(format!("{path}: object has too few properties"));
        }
    }
    if let Some(max_props) = schema.get("maxProperties").and_then(Value::as_u64) {
        if obj.len() > max_props as usize {
            errors.push(format!("{path}: object has too many properties"));
        }
    }
    if let Some(pn_schema) = schema.get("propertyNames").filter(|v| v.is_object()) {
        for field in obj.keys() {
            errors.extend(validate_value_inner(
                pn_schema,
                &Value::String(field.clone()),
                &format!("{path}.{field}"),
                raw,
                regex_cache,
                ctx,
            ));
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for field_val in required {
            if let Some(field) = field_val.as_str() {
                if !obj.contains_key(field) {
                    errors.push(format!("{path}.{field}: required"));
                }
            }
        }
    }
    for (field, child_schema) in properties {
        if let Some(child_val) = obj.get(field) {
            errors.extend(validate_value_inner(
                child_schema,
                child_val,
                &format!("{path}.{field}"),
                raw,
                regex_cache,
                ctx,
            ));
        }
    }
    match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            for field in obj.keys() {
                if !properties.contains_key(field) {
                    errors.push(format!("{path}.{field}: undeclared field"));
                }
            }
        }
        Some(add_schema) if add_schema.is_object() => {
            for (field, child_val) in obj {
                if !properties.contains_key(field) {
                    errors.extend(validate_value_inner(
                        add_schema,
                        child_val,
                        &format!("{path}.{field}"),
                        raw,
                        regex_cache,
                        ctx,
                    ));
                }
            }
        }
        _ => {}
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_equality_distinguishes_bool_and_int() {
        assert!(!json_values_equal(&json!(true), &json!(1)));
        assert!(!json_values_equal(&json!(false), &json!(0)));
        assert!(json_values_equal(&json!(1), &json!(1.0)));
        assert!(json_values_equal(&json!(true), &json!(true)));
    }

    #[test]
    fn compiled_validator_handles_unicode_lengths_refs_and_tagged_oneof() {
        let schemas = json!({
            "Node": {
                "type": "object",
                "additionalProperties": false,
                "required": ["value", "next"],
                "properties": {
                    "value": {"type": "string", "minLength": 2, "maxLength": 2},
                    "next": {"oneOf": [
                        {"$ref": "#/components/schemas/Node"},
                        {"type": "null"}
                    ]}
                }
            },
            "Text": {
                "type": "object",
                "additionalProperties": false,
                "required": ["type", "payload"],
                "properties": {"type": {"const": "text"}, "payload": {"type": "string"}}
            },
            "Tool": {
                "type": "object",
                "additionalProperties": false,
                "required": ["type", "payload"],
                "properties": {"type": {"const": "tool"}, "payload": {"type": "string"}}
            },
            "Union": {"oneOf": [
                {"$ref": "#/components/schemas/Text"},
                {"$ref": "#/components/schemas/Tool"}
            ]}
        });
        let set = CompiledSchemaSet::compile(schemas.as_object().unwrap());
        let node_ok = json!({"value": "😀x", "next": {"value": "ab", "next": null}});
        assert_eq!(set.decode("Node", &node_ok), Ok(()));
        assert_eq!(
            set.decode("Node", &json!({"value": "😀", "next": null})),
            Err(vec!["$.value: string is too short".to_owned()])
        );
        let union_ok = json!({"type": "text", "payload": "hi"});
        assert_eq!(set.decode("Union", &union_ok), Ok(()));
        assert_eq!(
            set.decode("Union", &json!({"type": "text", "payload": 42})),
            Err(vec!["$: expected exactly one variant".to_owned()])
        );
    }

    #[test]
    fn nonfinite_and_bigint_sentinels_match_python_semantics() {
        let schemas = json!({
            "Num": {"type": "number", "minimum": 0, "maximum": 100},
            "Int": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64}
        });
        let set = CompiledSchemaSet::compile(schemas.as_object().unwrap());
        // NaN is a valid number in Python validation (nan < 0 is False, nan > 100 is False).
        let nan = json!({"$__tofu_nonfinite__": "nan"});
        assert!(set.check("Num", &nan).unwrap());
        assert!(!set.check("Int", &nan).unwrap());
        let inf = json!({"$__tofu_nonfinite__": "inf"});
        assert!(!set.check("Num", &inf).unwrap());
        let big = json!({"$__tofu_int__": "9223372036854775808"});
        assert!(!set.check("Int", &big).unwrap());
    }
}
