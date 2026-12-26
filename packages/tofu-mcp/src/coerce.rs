//! LLM-shaped argument coercion to a tool's input schema
//! (`packages/tofu-mcp/src`, the Python oracle).
//!
//! The oracle's `anyOf`/`oneOf` choice tests object identity (`coerced is not
//! value`); [`coerce_one`] returns that fact alongside the value.

use serde_json::{Map, Value};

fn declared_type(schema: &Map<String, Value>) -> Option<&str> {
    match schema.get("type") {
        Some(Value::String(t)) => Some(t),
        Some(Value::Array(types)) => types
            .iter()
            .find(|t| t.as_str() != Some("null"))
            .and_then(Value::as_str),
        _ => None,
    }
}

fn python_int(text: &str) -> Option<Value> {
    let digits = text.trim_start_matches('-');
    if text.is_empty() || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if let Ok(v) = text.parse::<i64>() {
        return Some(Value::from(v));
    }
    text.parse::<u64>().ok().map(Value::from)
}

fn python_float(text: &str) -> Option<Value> {
    let cleaned = text.trim();
    let lower = cleaned.to_ascii_lowercase();
    if lower.contains("inf") || lower.contains("nan") {
        return None;
    }
    cleaned
        .parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
        .map(Value::Number)
}

fn matches_declared_type(value: &Value, schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    if let Some(t) = obj.get("type") {
        let matches_one = |name: &str| match name {
            "null" => value.is_null(),
            "boolean" => value.is_boolean(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "string" => value.is_string(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            _ => false,
        };
        if let Some(s) = t.as_str() {
            return matches_one(s);
        }
        if let Some(arr) = t.as_array() {
            return arr
                .iter()
                .any(|item| item.as_str().is_some_and(matches_one));
        }
    }
    false
}

/// `_coerce_one`: `(value, produced_new_object)`.
pub fn coerce_one(value: &Value, schema: &Value) -> (Value, bool) {
    let Some(schema) = schema.as_object() else {
        return (value.clone(), false);
    };
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema
            .get(key)
            .and_then(Value::as_array)
            .filter(|b| !b.is_empty())
        {
            // Only short-circuit non-string values on an already-matching branch
            // (so e.g. `null` stays `null` and an object matches `{"type":"object"}`
            // instead of being wrapped into an earlier `array` branch, while a
            // string like `"7"` still coerces through an earlier `integer` branch).
            if !value.is_string() {
                if let Some(matching) = branches
                    .iter()
                    .find(|branch| matches_declared_type(value, branch))
                {
                    return coerce_one(value, matching);
                }
            }
            for branch in branches {
                let (coerced, changed) = coerce_one(value, branch);
                if changed {
                    return (coerced, true);
                }
            }
            return (value.clone(), false);
        }
    }
    let declared = declared_type(schema);
    if value.is_null() {
        return (Value::Null, false);
    }
    match (declared, value) {
        (Some("integer"), Value::String(text)) => {
            let stripped = crate::pyjson::py_strip(text);
            match python_int(stripped) {
                Some(int) => (int, true),
                None => (value.clone(), false),
            }
        }
        (Some("integer"), Value::Number(n)) if n.is_f64() => {
            if let Some(f) = n.as_f64() {
                // `i64::MAX as f64` rounds up to 2^63, which overflows `as i64`.
                const TWO_POW_63: f64 = (1u64 << 63) as f64;
                if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f < TWO_POW_63 {
                    return (Value::Number((f as i64).into()), true);
                }
            }
            (value.clone(), false)
        }
        (Some("number"), Value::String(text)) => {
            match python_float(crate::pyjson::py_strip(text)) {
                Some(number) => (number, true),
                None => (value.clone(), false),
            }
        }
        (Some("boolean"), Value::String(text)) => {
            match crate::pyjson::py_strip(text).to_lowercase().as_str() {
                "true" | "1" | "yes" | "y" => (Value::Bool(true), true),
                "false" | "0" | "no" | "n" => (Value::Bool(false), true),
                _ => (value.clone(), false),
            }
        }
        (Some("array"), _) => {
            let items = match schema.get("items") {
                Some(items) if crate::pyos::truthy(Some(items)) => items.clone(),
                _ => Value::Object(Map::new()),
            };
            let (list, wrapped) = match value {
                Value::Array(list) => (list.clone(), false),
                Value::String(s) if s.trim().starts_with('[') => {
                    match serde_json::from_str::<Vec<Value>>(s.trim()) {
                        Ok(parsed) => (parsed, true),
                        Err(_) => (vec![value.clone()], true),
                    }
                }
                other => (vec![other.clone()], true),
            };
            if items.is_object() {
                let mut any_changed = wrapped;
                let coerced_list: Vec<Value> = list
                    .iter()
                    .map(|v| {
                        let (cv, c) = coerce_one(v, &items);
                        if c {
                            any_changed = true;
                        }
                        cv
                    })
                    .collect();
                (Value::Array(coerced_list), any_changed)
            } else {
                (Value::Array(list), wrapped)
            }
        }
        (Some("object"), Value::String(s)) if s.trim().starts_with('{') => {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(s.trim()) {
                let (coerced, _) = coerce_one(&Value::Object(map), &Value::Object(schema.clone()));
                (coerced, true)
            } else {
                (value.clone(), false)
            }
        }
        (Some("object"), Value::Object(map)) => {
            let props = match schema.get("properties") {
                Some(props) if crate::pyos::truthy(Some(props)) => props.clone(),
                _ => Value::Object(Map::new()),
            };
            match props.as_object() {
                Some(props) => {
                    let mut any_changed = false;
                    let out = map
                        .iter()
                        .map(|(k, v)| {
                            let next = match props.get(k) {
                                Some(s) => {
                                    let (cv, c) = coerce_one(v, s);
                                    if c {
                                        any_changed = true;
                                    }
                                    cv
                                }
                                None => v.clone(),
                            };
                            (k.clone(), next)
                        })
                        .collect();
                    (Value::Object(out), any_changed)
                }
                None => (value.clone(), false),
            }
        }
        _ => (value.clone(), false),
    }
}

/// `_coerce_args_to_schema`.
pub fn coerce_args_to_schema(arguments: &Value, schema: &Value) -> Value {
    let (Some(args), Some(schema)) = (arguments.as_object(), schema.as_object()) else {
        return arguments.clone();
    };
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return arguments.clone();
    };
    Value::Object(
        args.iter()
            .map(|(k, v)| match props.get(k).filter(|s| s.is_object()) {
                Some(sub) => (k.clone(), coerce_one(v, sub).0),
                None => (k.clone(), v.clone()),
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn llm_shaped_values_reach_the_declared_types() {
        let schema = json!({"properties": {
            "n": {"type": "integer"}, "f": {"type": ["number", "null"]}, "b": {"type": "boolean"},
            "l": {"type": "array", "items": {"type": "integer"}}, "u": {"anyOf": [{"type": "integer"}, {"type": "string"}]},
            "bad": {"type": "integer"}
        }});
        let out = coerce_args_to_schema(
            &json!({"n": " 12 ", "f": "1.5", "b": "Yes", "l": "3", "u": "7", "bad": "1.0", "other": "x"}),
            &schema,
        );
        assert_eq!(
            out,
            json!({"n": 12, "f": 1.5, "b": true, "l": [3], "u": 7, "bad": "1.0", "other": "x"})
        );

        // Nullable array must stay `null`, and an object must match its `object`
        // branch inside `anyOf` rather than getting wrapped into `[object]`.
        let union_schema = json!({"properties": {
            "arr": {"type": ["array", "null"], "items": {"type": "string"}},
            "either": {"anyOf": [
                {"type": "array", "items": {"type": "string"}},
                {"type": "object", "properties": {"count": {"type": "integer"}}}
            ]}
        }});
        let union_out = coerce_args_to_schema(
            &json!({"arr": null, "either": {"count": "5"}}),
            &union_schema,
        );
        assert_eq!(union_out, json!({"arr": null, "either": {"count": 5}}));
    }
}
