//! Shared local JSON Schema to TypeScript projection.

use serde_json::Value;

use crate::json;
use crate::yaml_json::python_json_ascii;

/// Project a local JSON Schema rule into a TypeScript type expression.
pub fn ts_type(rule: &Value) -> Result<String, String> {
    let map = json::object(rule, "json schema rule")?;
    if let Some(reference) = map.get("$ref") {
        let ref_str = json::string(reference, "$ref")?;
        return Ok(ref_str.rsplit('/').next().unwrap_or(ref_str).to_string());
    }
    if let Some(constant) = map.get("const") {
        return python_json_ascii(constant);
    }
    if let Some(enum_val) = map.get("enum") {
        let items = json::array(enum_val, "enum")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(python_json_ascii(item)?);
        }
        return Ok(parts.join(" | "));
    }
    if let Some(any_of) = map.get("anyOf") {
        let items = json::array(any_of, "anyOf")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(ts_type(item)?);
        }
        return Ok(parts.join(" | "));
    }
    if let Some(one_of) = map.get("oneOf") {
        let items = json::array(one_of, "oneOf")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(ts_type(item)?);
        }
        return Ok(parts.join(" | "));
    }
    let kind = json::field(map, "type", "json schema rule")?;
    if let Some(kinds) = kind.as_array() {
        let mut parts = Vec::with_capacity(kinds.len());
        for variant in kinds {
            let mut sub = map.clone();
            sub.insert("type".into(), variant.clone());
            parts.push(ts_type(&Value::Object(sub))?);
        }
        return Ok(parts.join(" | "));
    }
    let kind_str = json::string(kind, "type")?;
    match kind_str {
        "array" => {
            let items = json::field(map, "items", "array schema")?;
            Ok(format!("Array<{}>", ts_type(items)?))
        }
        "object" => {
            if let Some(additional) = map.get("additionalProperties") {
                if additional.is_object() && !map.contains_key("properties") {
                    return Ok(format!("Record<string, {}>", ts_type(additional)?));
                }
            }
            let required: Vec<&str> = match map.get("required") {
                Some(req_val) => {
                    let arr = json::array(req_val, "required")?;
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        out.push(json::string(item, "required item")?);
                    }
                    out
                }
                None => Vec::new(),
            };
            let properties = json::object(
                json::field(map, "properties", "object schema")?,
                "properties",
            )?;
            let mut out = String::from("{\n");
            for (k, v) in properties {
                let opt = if required.contains(&k.as_str()) {
                    ""
                } else {
                    "?"
                };
                out.push_str(&format!("  {k}{opt}: {};\n", ts_type(v)?));
            }
            out.push('}');
            Ok(out)
        }
        "integer" | "number" => Ok("number".into()),
        "string" => Ok("string".into()),
        "boolean" => Ok("boolean".into()),
        "null" => Ok("null".into()),
        other => Err(format!("unsupported JSON schema type {other:?}")),
    }
}

/// Resolve an internal JSON Pointer like `#/$defs/foo` or `#/a/0/b`.
pub fn resolve_pointer<'a>(root: &'a Value, pointer: &str) -> Result<&'a Value, String> {
    let trimmed = pointer.strip_prefix('#').unwrap_or(pointer);
    let trimmed = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let mut current = root;
    if trimmed.is_empty() {
        return Ok(current);
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() {
            continue;
        }
        if let Some(arr) = current.as_array() {
            let index: usize = segment
                .parse()
                .map_err(|_| format!("invalid array pointer segment {segment:?} in {pointer:?}"))?;
            current = arr
                .get(index)
                .ok_or_else(|| format!("pointer index {index} out of range in {pointer:?}"))?;
        } else if let Some(obj) = current.as_object() {
            current = obj
                .get(segment)
                .ok_or_else(|| format!("missing pointer key {segment:?} in {pointer:?}"))?;
        } else {
            return Err(format!(
                "cannot traverse pointer segment {segment:?} in {pointer:?}"
            ));
        }
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn projects_primitives_refs_consts_enums_and_unions() {
        assert_eq!(ts_type(&json!({"type": "string"})).unwrap(), "string");
        assert_eq!(ts_type(&json!({"type": "integer"})).unwrap(), "number");
        assert_eq!(ts_type(&json!({"type": "number"})).unwrap(), "number");
        assert_eq!(ts_type(&json!({"type": "boolean"})).unwrap(), "boolean");
        assert_eq!(ts_type(&json!({"type": "null"})).unwrap(), "null");

        assert_eq!(
            ts_type(&json!({"$ref": "#/$defs/ArtifactReceipt"})).unwrap(),
            "ArtifactReceipt"
        );
        assert_eq!(
            ts_type(&json!({"const": "tofu.v1"})).unwrap(),
            "\"tofu.v1\""
        );
        assert_eq!(ts_type(&json!({"const": 42})).unwrap(), "42");
        assert_eq!(
            ts_type(&json!({"enum": ["open", "closed", null]})).unwrap(),
            "\"open\" | \"closed\" | null"
        );
        assert_eq!(
            ts_type(&json!({"anyOf": [{"type": "string"}, {"type": "null"}]})).unwrap(),
            "string | null"
        );
        assert_eq!(
            ts_type(&json!({"oneOf": [{"$ref": "#/$defs/A"}, {"type": "integer"}]})).unwrap(),
            "A | number"
        );
        assert_eq!(
            ts_type(&json!({"type": ["string", "boolean", "null"]})).unwrap(),
            "string | boolean | null"
        );
    }

    #[test]
    fn projects_arrays_objects_optionals_and_additional_properties() {
        assert_eq!(
            ts_type(&json!({"type": "array", "items": {"$ref": "#/$defs/Item"}})).unwrap(),
            "Array<Item>"
        );
        assert_eq!(
            ts_type(&json!({
                "type": "object",
                "additionalProperties": {"type": "integer"}
            }))
            .unwrap(),
            "Record<string, number>"
        );

        let object_schema = json!({
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": {"type": "string"},
                "count": {"type": "integer"},
                "tags": {"type": "array", "items": {"type": "string"}}
            }
        });
        let rendered = ts_type(&object_schema).unwrap();
        assert_eq!(
            rendered,
            "{\n  id: string;\n  count?: number;\n  tags?: Array<string>;\n}"
        );
    }

    #[test]
    fn refuses_malformed_and_unsupported_schemas() {
        let non_obj = ts_type(&json!("string")).unwrap_err();
        assert!(non_obj.contains("json schema rule"), "{non_obj}");

        let unsupported = ts_type(&json!({"type": "binary"})).unwrap_err();
        assert_eq!(unsupported, "unsupported JSON schema type \"binary\"");

        let missing_type = ts_type(&json!({})).unwrap_err();
        assert!(missing_type.contains("type"), "{missing_type}");

        let missing_items = ts_type(&json!({"type": "array"})).unwrap_err();
        assert!(missing_items.contains("items"), "{missing_items}");

        let missing_props = ts_type(&json!({"type": "object"})).unwrap_err();
        assert!(missing_props.contains("properties"), "{missing_props}");

        let bad_ref = ts_type(&json!({"$ref": 123})).unwrap_err();
        assert!(bad_ref.contains("$ref"), "{bad_ref}");

        let bad_req = ts_type(&json!({
            "type": "object",
            "required": [123],
            "properties": {}
        }))
        .unwrap_err();
        assert!(bad_req.contains("required item"), "{bad_req}");
    }

    #[test]
    fn resolves_json_pointers_and_reports_exact_traversal_errors() {
        let root = json!({
            "$defs": {
                "Entry": {
                    "items": [{"name": "first"}, {"name": "second"}]
                }
            }
        });

        assert_eq!(resolve_pointer(&root, "#").unwrap(), &root);
        assert_eq!(resolve_pointer(&root, "#/").unwrap(), &root);
        assert_eq!(
            resolve_pointer(&root, "#/$defs/Entry/items/1/name").unwrap(),
            &json!("second")
        );

        let missing = resolve_pointer(&root, "#/$defs/Unknown").unwrap_err();
        assert_eq!(
            missing,
            "missing pointer key \"Unknown\" in \"#/$defs/Unknown\""
        );

        let bad_idx = resolve_pointer(&root, "#/$defs/Entry/items/foo").unwrap_err();
        assert_eq!(
            bad_idx,
            "invalid array pointer segment \"foo\" in \"#/$defs/Entry/items/foo\""
        );

        let oob = resolve_pointer(&root, "#/$defs/Entry/items/9").unwrap_err();
        assert_eq!(
            oob,
            "pointer index 9 out of range in \"#/$defs/Entry/items/9\""
        );

        let scalar = resolve_pointer(&root, "#/$defs/Entry/items/0/name/deep").unwrap_err();
        assert_eq!(
            scalar,
            "cannot traverse pointer segment \"deep\" in \"#/$defs/Entry/items/0/name/deep\""
        );
    }
}
