//! Shared canonical JSON, SHA-256, JSON-bounds, and Draft 2020-12 JSON Schema
//! validation utilities used across all 7 business domains.

use std::collections::HashSet;

use serde_json::{Map, Value};

/// Exact Python `json.dumps(val, ensure_ascii=True, separators=(',', ':'), sort_keys=True, allow_nan=False)`.
pub fn canonical_json_ascii(value: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_canonical_json(value, true, true, &mut out)?;
    Ok(out)
}

/// Exact Python `json.dumps(val, ensure_ascii=False, separators=(',', ':'), sort_keys=True, allow_nan=False)`.
pub fn canonical_json_utf8(value: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_canonical_json(value, false, true, &mut out)?;
    Ok(out)
}

/// Exact Python `json.dumps(val, ensure_ascii=True, separators=(',', ':'), sort_keys=False, allow_nan=False)`.
pub fn compact_json_ascii(value: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_canonical_json(value, true, false, &mut out)?;
    Ok(out)
}

/// Exact Python `json.dumps(val, ensure_ascii=False, separators=(',', ':'), sort_keys=False, allow_nan=False)`.
pub fn compact_json_utf8(value: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_canonical_json(value, false, false, &mut out)?;
    Ok(out)
}

fn write_json_str(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if ensure_ascii && (c as u32) >= 0x80 => {
                let code = c as u32;
                if code <= 0xFFFF {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn format_py_float(f: f64, raw: &serde_json::Number) -> Result<String, String> {
    if !f.is_finite() {
        return Err("Out of range float values are not JSON compliant".to_owned());
    }
    let s = serde_json::to_string(raw).map_err(|e| e.to_string())?;
    if let Some(pos) = s.find(['e', 'E']) {
        let mut mantissa = &s[..pos];
        if let Some(stripped) = mantissa.strip_suffix(".0") {
            mantissa = stripped;
        }
        let exp = &s[pos + 1..];
        let (sign, digits) = if let Some(rest) = exp.strip_prefix('-') {
            ('-', rest)
        } else if let Some(rest) = exp.strip_prefix('+') {
            ('+', rest)
        } else {
            ('+', exp)
        };
        if digits.len() == 1 {
            return Ok(format!("{mantissa}e{sign}0{digits}"));
        }
        return Ok(format!("{mantissa}e{sign}{digits}"));
    }
    let abs = f.abs();
    if abs > 0.0 && abs < 1e-4 {
        let neg = if f.is_sign_negative() { "-" } else { "" };
        let stripped = s.strip_prefix('-').unwrap_or(&s);
        if let Some(after_dot) = stripped.strip_prefix("0.") {
            let zeros = after_dot.bytes().take_while(|&b| b == b'0').count();
            let sig = &after_dot[zeros..];
            let exp_val = zeros + 1;
            let mant = if sig.len() == 1 {
                sig.to_owned()
            } else {
                format!("{}.{}", &sig[..1], &sig[1..])
            };
            return Ok(format!("{neg}{mant}e-{exp_val:02}"));
        }
    }
    Ok(s)
}

fn write_canonical_json(
    value: &Value,
    ensure_ascii: bool,
    sort_keys: bool,
    out: &mut String,
) -> Result<(), String> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_py_float(f, n)?);
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_json_str(s, ensure_ascii, out),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json(item, ensure_ascii, sort_keys, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_keys {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_str(k, ensure_ascii, out);
                    out.push(':');
                    write_canonical_json(&map[k], ensure_ascii, sort_keys, out)?;
                }
            } else {
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_str(k, ensure_ascii, out);
                    out.push(':');
                    write_canonical_json(v, ensure_ascii, sort_keys, out)?;
                }
            }
            out.push('}');
        }
    }
    Ok(())
}

pub use tofu_bytes_util::sha256_hex;

pub fn canonical_sha256_utf8(value: &Value) -> Result<String, String> {
    let encoded = canonical_json_utf8(value)?;
    Ok(sha256_hex(encoded.as_bytes()))
}

pub fn canonical_sha256_ascii(value: &Value) -> Result<String, String> {
    let encoded = canonical_json_ascii(value)?;
    Ok(sha256_hex(encoded.as_bytes()))
}

/// Strictly distinguish JSON integers (`1`, `-5`, `0`) from floats (`1.0`, `1.5`) and booleans.
pub fn is_strict_int(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

pub fn as_strict_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) if n.is_i64() => n.as_i64(),
        _ => None,
    }
}

pub fn as_strict_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) if n.is_u64() => n.as_u64(),
        _ => None,
    }
}

pub fn is_json_number(v: &Value) -> bool {
    matches!(v, Value::Number(_))
}

fn number_as_i128(n: &serde_json::Number) -> Option<i128> {
    n.as_i64()
        .map(i128::from)
        .or_else(|| n.as_u64().map(i128::from))
}

/// Exact numeric equality for schema semantics (`1 == 1.0`, bool distinct).
/// Integers compare as integers and floats only convert to an integer when
/// they are exactly integral and in range — a blanket `as_f64` fallback
/// would equate distinct large integers (9007199254740993 vs
/// 9007199254740992.0) that Python compares exactly.
fn json_numbers_equal(x: &serde_json::Number, y: &serde_json::Number) -> bool {
    match (number_as_i128(x), number_as_i128(y)) {
        (Some(xi), Some(yi)) => xi == yi,
        (Some(xi), None) => float_equals_int(y.as_f64(), xi),
        (None, Some(yi)) => float_equals_int(x.as_f64(), yi),
        (None, None) => x.as_f64() == y.as_f64(),
    }
}

fn float_equals_int(f: Option<f64>, i: i128) -> bool {
    let Some(f) = f else { return false };
    f.is_finite()
        && f.fract() == 0.0
        && f >= i128::MIN as f64
        && f < -(i128::MIN as f64)
        && f as i128 == i
}

/// Strict JSON equality (unlike Python `True == 1` or `1 == 1.0`, JSON schema treats
/// `bool` as distinct from numbers, and compares numbers numerically: `1 == 1.0` in JSON Schema!).
pub fn json_schema_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => json_numbers_equal(x, y),
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| json_schema_equal(x, y))
        }
        (Value::Object(xm), Value::Object(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .all(|(k, xv)| ym.get(k).is_some_and(|yv| json_schema_equal(xv, yv)))
        }
        _ => false,
    }
}

/// Strict Python-like JSON value equality where `bool != number` and `int == int`, `float == float`.
/// Integers never equal floats here, even integral ones (`1 != 1.0`), and
/// integer comparison stays exact at any magnitude.
pub fn strict_json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => match (number_as_i128(x), number_as_i128(y)) {
            (Some(xi), Some(yi)) => xi == yi,
            (None, None) => x.as_f64() == y.as_f64(),
            _ => false,
        },
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| strict_json_equal(x, y))
        }
        (Value::Object(xm), Value::Object(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .all(|(k, xv)| ym.get(k).is_some_and(|yv| strict_json_equal(xv, yv)))
        }
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct SchemaViolation {
    pub path: Vec<String>,
    pub message: String,
}

impl SchemaViolation {
    pub fn dot_path(&self, fallback: &str) -> String {
        if self.path.is_empty() {
            fallback.to_owned()
        } else {
            self.path.join(".")
        }
    }

    pub fn slash_path(&self) -> String {
        if self.path.is_empty() {
            String::new()
        } else {
            format!("/{}", self.path.join("/"))
        }
    }
}

/// Resolve a JSON Pointer like `#/$defs/goal` against `root`.
pub fn resolve_pointer<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer == "#" || pointer.is_empty() {
        return Some(root);
    }
    let stripped = pointer.strip_prefix("#/")?;
    let mut cur = root;
    for raw_part in stripped.split('/') {
        let part = raw_part.replace("~1", "/").replace("~0", "~");
        match cur {
            Value::Object(map) => {
                cur = map.get(&part)?;
            }
            Value::Array(arr) => {
                let idx: usize = part.parse().ok()?;
                cur = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

/// `regex::RegexBuilder` documented defaults (10 MiB NFA size limit, matching
/// `tofu-core-rs/src/engine/tools/search.rs`, and 2 MiB hybrid DFA cache) and
/// `regex_automata::meta::Config::get_dfa_size_limit` default (40 KiB) for
/// `fancy_regex::RegexBuilder::delegate_dfa_size_limit`.
const REGEX_SIZE_LIMIT_BYTES: usize = 10 * (1 << 20);
const REGEX_DFA_SIZE_LIMIT_BYTES: usize = 2 * (1 << 20);
const REGEX_AUTOMATA_DFA_SIZE_LIMIT_BYTES: usize = 40 * (1 << 10);

fn match_regex_pattern(pattern: &str, text: &str) -> Result<bool, String> {
    // JSON Schema regexes are ECMA-262 / Python `re.search` semantics; note Python
    // `$` without `(?m)` can match before a trailing `\n`, whereas Rust `regex` `$`
    // matches end-of-text only (matching our stricter contract tests like `test_definition_contract`!).
    match regex::RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT_BYTES)
        .build()
    {
        Ok(re) => return Ok(re.is_match(text)),
        Err(err @ regex::Error::CompiledTooBig(_)) => return Err(format!("invalid regex: {err}")),
        Err(_) => {}
    }
    let fre = fancy_regex::RegexBuilder::new(pattern)
        .delegate_size_limit(REGEX_SIZE_LIMIT_BYTES)
        .delegate_dfa_size_limit(REGEX_AUTOMATA_DFA_SIZE_LIMIT_BYTES)
        .build()
        .map_err(|e| format!("invalid regex: {e}"))?;
    fre.is_match(text).map_err(|e| format!("regex error: {e}"))
}

fn matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => match value {
            Value::Number(n) => n.is_i64() || n.is_u64(),
            _ => false,
        },
        _ => false,
    }
}

fn value_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn validate_inner(
    root: &Value,
    schema: &Value,
    value: &Value,
    path: &mut Vec<String>,
    depth: usize,
) -> Result<(), SchemaViolation> {
    if depth > 96 {
        return Err(SchemaViolation {
            path: path.clone(),
            message: "schema validation recursion limit exceeded".to_owned(),
        });
    }
    match schema {
        Value::Bool(true) => Ok(()),
        Value::Bool(false) => Err(SchemaViolation {
            path: path.clone(),
            message: "False schema does not allow any value".to_owned(),
        }),
        Value::Object(obj) => {
            // $ref
            if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
                let target = resolve_pointer(root, ref_str).ok_or_else(|| SchemaViolation {
                    path: path.clone(),
                    message: format!("unresolved schema $ref: {ref_str}"),
                })?;
                validate_inner(root, target, value, path, depth + 1)?;
            }

            // type
            if let Some(ty) = obj.get("type") {
                let ok = match ty {
                    Value::String(s) => matches_type(value, s),
                    Value::Array(arr) => arr
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|s| matches_type(value, s)),
                    _ => true,
                };
                if !ok {
                    return Err(SchemaViolation {
                        path: path.clone(),
                        message: format!("value is not of type {ty}"),
                    });
                }
            }

            // const
            if let Some(c) = obj.get("const") {
                if !json_schema_equal(value, c) {
                    return Err(SchemaViolation {
                        path: path.clone(),
                        message: format!("{c} was expected"),
                    });
                }
            }

            // enum
            if let Some(Value::Array(variants)) = obj.get("enum") {
                if !variants.iter().any(|v| json_schema_equal(value, v)) {
                    return Err(SchemaViolation {
                        path: path.clone(),
                        message: "value is not one of the allowed enum variants".to_owned(),
                    });
                }
            }

            // String keywords
            if let Value::String(s) = value {
                let char_len = s.chars().count();
                if let Some(min_len) = obj.get("minLength").and_then(Value::as_u64) {
                    if (char_len as u64) < min_len {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("string is shorter than minLength {min_len}"),
                        });
                    }
                }
                if let Some(max_len) = obj.get("maxLength").and_then(Value::as_u64) {
                    if (char_len as u64) > max_len {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("string is longer than maxLength {max_len}"),
                        });
                    }
                }
                if let Some(pat) = obj.get("pattern").and_then(Value::as_str) {
                    match match_regex_pattern(pat, s) {
                        Ok(true) => {}
                        Ok(false) => {
                            return Err(SchemaViolation {
                                path: path.clone(),
                                message: format!("string does not match pattern {pat:?}"),
                            });
                        }
                        Err(msg) => {
                            return Err(SchemaViolation {
                                path: path.clone(),
                                message: msg,
                            });
                        }
                    }
                }
            }

            // Number keywords
            if let Value::Number(n) = value {
                let check_bound = |bound: &Value, cmp: &str| -> bool {
                    // Use exact integer comparison when both are integers to preserve 64-bit precision!
                    if let (Some(vi), Some(bi)) = (n.as_i64(), bound.as_i64()) {
                        return match cmp {
                            ">=" => vi >= bi,
                            "<=" => vi <= bi,
                            ">" => vi > bi,
                            "<" => vi < bi,
                            _ => true,
                        };
                    }
                    if let (Some(vu), Some(bu)) = (n.as_u64(), bound.as_u64()) {
                        return match cmp {
                            ">=" => vu >= bu,
                            "<=" => vu <= bu,
                            ">" => vu > bu,
                            "<" => vu < bu,
                            _ => true,
                        };
                    }
                    if let (Some(vf), Some(bf)) = (n.as_f64(), value_as_f64(bound)) {
                        return match cmp {
                            ">=" => vf >= bf,
                            "<=" => vf <= bf,
                            ">" => vf > bf,
                            "<" => vf < bf,
                            _ => true,
                        };
                    }
                    false
                };
                if let Some(min_v) = obj.get("minimum") {
                    if !check_bound(min_v, ">=") {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("{n} is less than the minimum of {min_v}"),
                        });
                    }
                }
                if let Some(max_v) = obj.get("maximum") {
                    if !check_bound(max_v, "<=") {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("{n} is greater than the maximum of {max_v}"),
                        });
                    }
                }
                if let Some(emin_v) = obj.get("exclusiveMinimum") {
                    if !check_bound(emin_v, ">") {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("{n} is less than or equal to {emin_v}"),
                        });
                    }
                }
                if let Some(emax_v) = obj.get("exclusiveMaximum") {
                    if !check_bound(emax_v, "<") {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("{n} is greater than or equal to {emax_v}"),
                        });
                    }
                }
                if let Some(mult) = obj.get("multipleOf").and_then(value_as_f64) {
                    if let Some(vf) = n.as_f64() {
                        if mult > 0.0 {
                            let ratio = vf / mult;
                            if (ratio - ratio.round()).abs() > 1e-9 {
                                return Err(SchemaViolation {
                                    path: path.clone(),
                                    message: format!("{n} is not a multiple of {mult}"),
                                });
                            }
                        }
                    }
                }
            }

            // Array keywords
            if let Value::Array(arr) = value {
                if let Some(min_items) = obj.get("minItems").and_then(Value::as_u64) {
                    if (arr.len() as u64) < min_items {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("array has fewer than {min_items} items"),
                        });
                    }
                }
                if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64) {
                    if (arr.len() as u64) > max_items {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("array has more than {max_items} items"),
                        });
                    }
                }
                if obj.get("uniqueItems") == Some(&Value::Bool(true)) {
                    for i in 0..arr.len() {
                        for j in (i + 1)..arr.len() {
                            if json_schema_equal(&arr[i], &arr[j]) {
                                return Err(SchemaViolation {
                                    path: path.clone(),
                                    message: "array has non-unique elements".to_owned(),
                                });
                            }
                        }
                    }
                }
                let mut prefix_len = 0usize;
                if let Some(Value::Array(prefix)) = obj.get("prefixItems") {
                    prefix_len = prefix.len();
                    for (idx, (item, sub)) in arr.iter().zip(prefix.iter()).enumerate() {
                        path.push(idx.to_string());
                        let res = validate_inner(root, sub, item, path, depth + 1);
                        path.pop();
                        res?;
                    }
                }
                if let Some(items_schema) = obj.get("items") {
                    for (idx, item) in arr.iter().enumerate().skip(prefix_len) {
                        path.push(idx.to_string());
                        let res = validate_inner(root, items_schema, item, path, depth + 1);
                        path.pop();
                        res?;
                    }
                }
            }

            // Object keywords
            if let Value::Object(map) = value {
                if let Some(min_p) = obj.get("minProperties").and_then(Value::as_u64) {
                    if (map.len() as u64) < min_p {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("object has fewer than {min_p} properties"),
                        });
                    }
                }
                if let Some(max_p) = obj.get("maxProperties").and_then(Value::as_u64) {
                    if (map.len() as u64) > max_p {
                        return Err(SchemaViolation {
                            path: path.clone(),
                            message: format!("object has more than {max_p} properties"),
                        });
                    }
                }
                if let Some(Value::Array(req)) = obj.get("required") {
                    for req_key in req.iter().filter_map(Value::as_str) {
                        if !map.contains_key(req_key) {
                            return Err(SchemaViolation {
                                path: path.clone(),
                                message: format!("'{req_key}' is a required property"),
                            });
                        }
                    }
                }
                if let Some(Value::Object(dep_req)) = obj.get("dependentRequired") {
                    for (trigger, needed) in dep_req {
                        if map.contains_key(trigger) {
                            if let Value::Array(needed_arr) = needed {
                                for nk in needed_arr.iter().filter_map(Value::as_str) {
                                    if !map.contains_key(nk) {
                                        return Err(SchemaViolation {
                                            path: path.clone(),
                                            message: format!(
                                                "'{nk}' is a dependency of '{trigger}'"
                                            ),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(prop_names) = obj.get("propertyNames") {
                    for k in map.keys() {
                        let kv = Value::String(k.clone());
                        validate_inner(root, prop_names, &kv, path, depth + 1)?;
                    }
                }

                let props = obj.get("properties").and_then(Value::as_object);
                let pattern_props = obj.get("patternProperties").and_then(Value::as_object);
                let additional = obj.get("additionalProperties");

                let mut matched_keys: HashSet<&str> = HashSet::new();
                if let Some(p_map) = props {
                    for (k, sub_schema) in p_map {
                        if let Some(v) = map.get(k) {
                            matched_keys.insert(k.as_str());
                            path.push(k.clone());
                            let res = validate_inner(root, sub_schema, v, path, depth + 1);
                            path.pop();
                            res?;
                        }
                    }
                }
                if let Some(pp_map) = pattern_props {
                    for (k, v) in map {
                        for (pat, sub_schema) in pp_map {
                            let matched =
                                match_regex_pattern(pat, k).map_err(|msg| SchemaViolation {
                                    path: path.clone(),
                                    message: msg,
                                })?;
                            if matched {
                                matched_keys.insert(k.as_str());
                                path.push(k.clone());
                                let res = validate_inner(root, sub_schema, v, path, depth + 1);
                                path.pop();
                                res?;
                            }
                        }
                    }
                }
                if let Some(Value::Object(dep_schemas)) = obj.get("dependentSchemas") {
                    for (trigger_key, dep_schema) in dep_schemas {
                        if map.contains_key(trigger_key) {
                            validate_inner(root, dep_schema, value, path, depth + 1)?;
                        }
                    }
                }
                if let Some(add_schema) = additional {
                    for (k, v) in map {
                        if !matched_keys.contains(k.as_str()) {
                            match add_schema {
                                Value::Bool(true) => {}
                                Value::Bool(false) => {
                                    return Err(SchemaViolation {
                                        path: path.clone(),
                                        message: format!(
                                            "Additional properties are not allowed ('{k}' was unexpected)"
                                        ),
                                    });
                                }
                                sub => {
                                    path.push(k.clone());
                                    let res = validate_inner(root, sub, v, path, depth + 1);
                                    path.pop();
                                    res?;
                                }
                            }
                        }
                    }
                }
            }

            // Combinators
            if let Some(Value::Array(all_of)) = obj.get("allOf") {
                for sub in all_of {
                    validate_inner(root, sub, value, path, depth + 1)?;
                }
            }
            if let Some(Value::Array(any_of)) = obj.get("anyOf") {
                let mut ok = false;
                let mut first_err = None;
                for sub in any_of {
                    let mut sub_path = path.clone();
                    match validate_inner(root, sub, value, &mut sub_path, depth + 1) {
                        Ok(()) => {
                            ok = true;
                            break;
                        }
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                }
                if !ok {
                    return Err(first_err.unwrap_or_else(|| SchemaViolation {
                        path: path.clone(),
                        message: "value did not match anyOf schema".to_owned(),
                    }));
                }
            }
            if let Some(Value::Array(one_of)) = obj.get("oneOf") {
                let mut matches = 0usize;
                for sub in one_of {
                    let mut sub_path = path.clone();
                    if validate_inner(root, sub, value, &mut sub_path, depth + 1).is_ok() {
                        matches += 1;
                    }
                }
                if matches != 1 {
                    return Err(SchemaViolation {
                        path: path.clone(),
                        message: format!(
                            "value is not valid under exactly one of oneOf (matched {matches})"
                        ),
                    });
                }
            }
            if let Some(not_schema) = obj.get("not") {
                let mut sub_path = path.clone();
                if validate_inner(root, not_schema, value, &mut sub_path, depth + 1).is_ok() {
                    return Err(SchemaViolation {
                        path: path.clone(),
                        message: "value matched forbidden 'not' schema".to_owned(),
                    });
                }
            }
            if let Some(if_schema) = obj.get("if") {
                let mut sub_path = path.clone();
                if validate_inner(root, if_schema, value, &mut sub_path, depth + 1).is_ok() {
                    if let Some(then_schema) = obj.get("then") {
                        validate_inner(root, then_schema, value, path, depth + 1)?;
                    }
                } else if let Some(else_schema) = obj.get("else") {
                    validate_inner(root, else_schema, value, path, depth + 1)?;
                }
            }

            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validate `value` against a Draft 2020-12 `schema` using `root` for `$ref` resolution.
pub fn validate_schema(root: &Value, schema: &Value, value: &Value) -> Result<(), SchemaViolation> {
    let mut path = Vec::new();
    validate_inner(root, schema, value, &mut path, 0)
}

/// Validate `value` against `#/$defs/<def_name>` inside `root_doc`.
pub fn validate_def(
    root_doc: &Value,
    def_name: &str,
    value: &Value,
) -> Result<(), SchemaViolation> {
    let mut wrapper = Map::new();
    wrapper.insert(
        "$ref".to_owned(),
        Value::String(format!("#/$defs/{def_name}")),
    );
    validate_schema(root_doc, &Value::Object(wrapper), value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_regex_pattern_handles_valid_lookahead_invalid_and_oversized() {
        assert_eq!(match_regex_pattern(r"^foo[0-9]+$", "foo42"), Ok(true));
        assert_eq!(match_regex_pattern(r"^foo[0-9]+$", "bar"), Ok(false));
        assert_eq!(
            match_regex_pattern(r"^(?=.*[a-z])[a-z0-9]+$", "a1"),
            Ok(true)
        );
        assert_eq!(
            match_regex_pattern(r"^(?=.*[a-z])[a-z0-9]+$", "12"),
            Ok(false)
        );

        let bad = match_regex_pattern("[unterminated", "a").unwrap_err();
        assert!(bad.starts_with("invalid regex: "), "{bad}");

        // Oversized linear regex must reject directly via `regex::Error::CompiledTooBig`
        // rather than falling through to `fancy_regex`.
        let oversized = match_regex_pattern(r"\p{L}{1000}", "a").unwrap_err();
        assert!(
            oversized.starts_with("invalid regex: ")
                && oversized.contains("exceeds size limit")
                && !oversized.contains("Error compiling regex"),
            "unexpected oversized error: {oversized}"
        );

        // Oversized lookaround delegate must also be rejected.
        let oversized_fancy = match_regex_pattern(r"(?=a)\p{L}{1000}", "a").unwrap_err();
        assert!(
            oversized_fancy.starts_with("invalid regex: "),
            "{oversized_fancy}"
        );
    }
}
