//! Bounded, request-local tool API documentation for code-first experiments.
//!
//! Mirrors `lib/tools/code_api.py`.

use std::collections::{HashMap, HashSet};

use percent_encoding::percent_decode_str;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::contracts::clone_decoded_result_schema;
use crate::json_exact::dump_python_json;

pub const CODE_API_INLINE_TARGET_TOKENS: usize = 1200;
pub const MAX_CODE_API_BYTES: usize = 32768;
pub const MAX_CODE_API_METHODS: usize = 64;
pub const MAX_CODE_API_INDEX_SUMMARY_CHARS: usize = 120;

fn canonical_json(value: &Value) -> String {
    dump_python_json(value, true, true)
}

struct TypeProjector<'a> {
    root: &'a Value,
    targets: HashMap<String, Option<&'a Value>>,
    remaining_nodes: isize,
    remaining_chars: isize,
}

impl<'a> TypeProjector<'a> {
    fn new(root: &'a Value) -> Self {
        Self {
            root,
            targets: HashMap::new(),
            remaining_nodes: MAX_CODE_API_BYTES as isize,
            remaining_chars: MAX_CODE_API_BYTES as isize,
        }
    }

    fn local_target(&mut self, reference: &str) -> Option<&'a Value> {
        if let Some(cached) = self.targets.get(reference) {
            return *cached;
        }
        let target = self.resolve_pointer(reference);
        self.targets.insert(reference.to_string(), target);
        target
    }

    fn resolve_pointer(&self, reference: &str) -> Option<&'a Value> {
        let raw_frag = reference.strip_prefix('#')?;
        let fragment = percent_decode_str(raw_frag).decode_utf8().ok()?;
        if !fragment.is_empty() && !fragment.starts_with('/') {
            return None;
        }
        let mut target = self.root;
        if !fragment.is_empty() {
            for encoded in fragment[1..].split('/') {
                // Check for invalid `~` escapes (must be followed by 0 or 1)
                let bytes = encoded.as_bytes();
                for (i, &b) in bytes.iter().enumerate() {
                    if b == b'~' {
                        let next = bytes.get(i + 1).copied();
                        if !matches!(next, Some(b'0' | b'1')) {
                            return None;
                        }
                    }
                }
                let key = encoded.replace("~1", "/").replace("~0", "~");
                match target {
                    Value::Object(map) => {
                        target = map.get(&key)?;
                    }
                    Value::Array(arr) => {
                        if key != "0"
                            && !(key.starts_with(|c: char| ('1'..='9').contains(&c))
                                && key.bytes().all(|b| b.is_ascii_digit()))
                        {
                            return None;
                        }
                        let idx: usize = key.parse().ok()?;
                        target = arr.get(idx)?;
                    }
                    _ => return None,
                }
            }
        }
        if target.is_object() {
            Some(target)
        } else {
            None
        }
    }

    fn charge(&mut self, text: String) -> Result<String, ()> {
        self.remaining_chars -= text.chars().count() as isize;
        if self.remaining_chars < 0 {
            return Err(());
        }
        Ok(text)
    }

    fn render(
        &mut self,
        value: &'a Value,
        level: usize,
        active: &HashSet<String>,
    ) -> Result<String, ()> {
        self.remaining_nodes -= 1;
        if self.remaining_nodes < 0 {
            return Err(());
        }
        let Some(obj) = value.as_object() else {
            return self.charge("unknown".to_string());
        };
        if level >= 8 {
            return self.charge("unknown".to_string());
        }

        if let Some(ref_val) = obj.get("$ref") {
            let Some(reference) = ref_val.as_str() else {
                return self.charge("unknown".to_string());
            };
            if active.contains(reference) {
                return self.charge("unknown".to_string());
            }
            let Some(target) = self.local_target(reference) else {
                return self.charge("unknown".to_string());
            };
            let mut next_active = active.clone();
            next_active.insert(reference.to_string());
            let mut resolved = self.render(target, level + 1, &next_active)?;
            let has_sibling_constraint = ["type", "enum", "anyOf", "oneOf", "allOf"]
                .iter()
                .any(|k| obj.contains_key(*k));
            if has_sibling_constraint {
                let mut siblings = Map::new();
                for (k, v) in obj {
                    if k != "$ref" {
                        siblings.insert(k.clone(), v.clone());
                    }
                }
                let sib_val = Value::Object(siblings);
                let sib_rendered = self.render_owned(&sib_val, level + 1, active)?;
                resolved = format!("({resolved}) & ({sib_rendered})");
            }
            return self.charge(resolved);
        }

        self.render_without_ref(obj, level, active)
    }

    fn render_owned(
        &mut self,
        value: &Value,
        level: usize,
        active: &HashSet<String>,
    ) -> Result<String, ()> {
        self.remaining_nodes -= 1;
        if self.remaining_nodes < 0 {
            return Err(());
        }
        let Some(obj) = value.as_object() else {
            return self.charge("unknown".to_string());
        };
        if level >= 8 {
            return self.charge("unknown".to_string());
        }
        if let Some(ref_val) = obj.get("$ref") {
            let Some(reference) = ref_val.as_str() else {
                return self.charge("unknown".to_string());
            };
            if active.contains(reference) {
                return self.charge("unknown".to_string());
            }
            let Some(target) = self.local_target(reference) else {
                return self.charge("unknown".to_string());
            };
            let mut next_active = active.clone();
            next_active.insert(reference.to_string());
            let mut resolved = self.render(target, level + 1, &next_active)?;
            let has_sibling_constraint = ["type", "enum", "anyOf", "oneOf", "allOf"]
                .iter()
                .any(|k| obj.contains_key(*k));
            if has_sibling_constraint {
                let mut siblings = Map::new();
                for (k, v) in obj {
                    if k != "$ref" {
                        siblings.insert(k.clone(), v.clone());
                    }
                }
                let sib_val = Value::Object(siblings);
                let sib_rendered = self.render_owned(&sib_val, level + 1, active)?;
                resolved = format!("({resolved}) & ({sib_rendered})");
            }
            return self.charge(resolved);
        }
        self.render_without_ref(obj, level, active)
    }

    fn render_without_ref(
        &mut self,
        obj: &Map<String, Value>,
        level: usize,
        active: &HashSet<String>,
    ) -> Result<String, ()> {
        for (keyword, separator) in [("anyOf", " | "), ("oneOf", " | "), ("allOf", " & ")] {
            if let Some(alts) = obj.get(keyword).and_then(Value::as_array) {
                if !alts.is_empty() {
                    if !alts.iter().all(Value::is_object) {
                        return self.charge("unknown".to_string());
                    }
                    let mut rendered = Vec::with_capacity(alts.len());
                    for part in alts {
                        rendered.push(self.render_owned(part, level + 1, active)?);
                    }
                    if keyword != "allOf" && rendered.iter().any(|r| r == "unknown") {
                        return self.charge("unknown".to_string());
                    }
                    if keyword == "allOf" {
                        rendered = rendered.into_iter().map(|p| format!("({p})")).collect();
                    }
                    return self.charge(format!("({})", rendered.join(separator)));
                }
            }
        }

        if let Some(en) = obj.get("enum").and_then(Value::as_array) {
            if !en.is_empty()
                && en.iter().all(|part| {
                    part.is_null() || part.is_string() || part.is_number() || part.is_boolean()
                })
            {
                let parts: Vec<String> = en.iter().map(canonical_json).collect();
                return self.charge(parts.join(" | "));
            }
        }

        if let Some(kind) = obj.get("type") {
            if let Some(arr) = kind.as_array() {
                let mut parts = Vec::with_capacity(arr.len());
                for part in arr {
                    let mut cloned = obj.clone();
                    cloned.insert("type".into(), part.clone());
                    let v = Value::Object(cloned);
                    parts.push(self.render_owned(&v, level + 1, active)?);
                }
                return self.charge(parts.join(" | "));
            }
            if let Some(k) = kind.as_str() {
                if k == "object" {
                    let Some(props) = obj.get("properties").and_then(Value::as_object) else {
                        return self.charge("Record<string, unknown>".to_string());
                    };
                    let required: HashSet<&str> = obj
                        .get("required")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let mut prop_keys: Vec<&String> = props.keys().collect();
                    prop_keys.sort();
                    let mut fields = Vec::with_capacity(prop_keys.len() + 1);
                    for name in prop_keys {
                        let opt = if required.contains(name.as_str()) {
                            ""
                        } else {
                            "?"
                        };
                        let ty = self.render_owned(&props[name], level + 1, active)?;
                        fields.push(format!(
                            "{}{}: {}",
                            canonical_json(&Value::String(name.clone())),
                            opt,
                            ty
                        ));
                    }
                    if obj.get("additionalProperties") != Some(&Value::Bool(false)) {
                        fields.push("[key: string]: unknown".to_string());
                    }
                    return self.charge(format!("{{{}}}", fields.join("; ")));
                }
                if k == "array" {
                    let items = obj.get("items").unwrap_or(&Value::Null);
                    let inner = self.render_owned(items, level + 1, active)?;
                    return self.charge(format!("Array<{inner}>"));
                }
                let mapped = match k {
                    "string" => "string",
                    "integer" => "number | bigint",
                    "number" => "number",
                    "boolean" => "boolean",
                    "null" => "null",
                    _ => "unknown",
                };
                return self.charge(mapped.to_string());
            }
        }
        self.charge("unknown".to_string())
    }
}

pub fn render_ts_type(schema: &Value, depth: usize) -> String {
    let mut projector = TypeProjector::new(schema);
    let active = HashSet::new();
    projector
        .render(schema, depth, &active)
        .unwrap_or_else(|_| "unknown".to_string())
}

pub fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

/// Compile the complete Tool API documentation string + proof metadata,
/// or return an explicit fallback reason.
pub fn prepare_complete_code_api(catalog: &[Value], excluded_names: &HashSet<String>) -> Value {
    let mut methods: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut size: usize = 0;

    for tool in catalog {
        let Some(tool_map) = tool.as_object() else {
            return json!({"ok": false, "proof": {"reason": "code_api_non_function_catalog"}});
        };
        if tool_map.get("type").and_then(Value::as_str) != Some("function") {
            return json!({"ok": false, "proof": {"reason": "code_api_non_function_catalog"}});
        }
        let Some(function) = tool_map.get("function").and_then(Value::as_object) else {
            return json!({"ok": false, "proof": {"reason": "code_api_invalid_catalog"}});
        };
        let name_opt = function.get("name").and_then(Value::as_str);
        if let Some(n) = name_opt {
            if excluded_names.contains(n) {
                continue;
            }
        }
        let Some(name) = name_opt else {
            return json!({"ok": false, "proof": {"reason": "code_api_ambiguous_catalog"}});
        };
        if name.is_empty() || !seen.insert(name.to_string()) {
            return json!({"ok": false, "proof": {"reason": "code_api_ambiguous_catalog"}});
        }
        let Some(parameters) = function.get("parameters").filter(|p| p.is_object()) else {
            return json!({"ok": false, "proof": {"reason": "code_api_invalid_schema"}});
        };
        let mut descriptor = Map::new();
        descriptor.insert("name".into(), Value::String(name.to_string()));
        descriptor.insert(
            "description".into(),
            function
                .get("description")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        descriptor.insert("parameters".into(), parameters.clone());
        if let Some(drs) = tool_map
            .get("decoded_result_schema")
            .filter(|v| !v.is_null())
        {
            match clone_decoded_result_schema(drs) {
                Ok(cloned) => {
                    descriptor.insert("decoded_result_schema".into(), cloned);
                }
                Err(_) => {
                    return json!({"ok": false, "proof": {"reason": "code_api_invalid_schema"}});
                }
            }
        }
        let encoded = canonical_json(&Value::Object(descriptor));
        size += encoded.len();
        if size > MAX_CODE_API_BYTES || methods.len() >= MAX_CODE_API_METHODS {
            return json!({"ok": false, "proof": {"reason": "code_api_metadata_bound"}});
        }
        methods.push((name.to_string(), encoded));
    }

    if methods.is_empty() {
        return json!({"ok": false, "proof": {"reason": "code_api_empty_catalog"}});
    }

    methods.sort_by(|a, b| a.0.cmp(&b.0));

    let mut lines: Vec<String> = vec![
        "Tool API: call these exact names from JavaScript using tools.invoke.".to_string(),
        "Signatures document successful decoded values, not executable TypeScript. Undeclared outputs are unknown; inspect structure in code or return keys/types or a small sample. Declared schemas do not establish completeness or freshness. Exact JSON schemas follow.".to_string(),
        "interface ToolAPI {".to_string(),
    ];

    let mut group_order: Vec<String> = Vec::new();
    let mut group_names_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut group_def_map: HashMap<String, Map<String, Value>> = HashMap::new();

    for (name, encoded) in methods {
        let Ok(Value::Object(definition)) = serde_json::from_str::<Value>(&encoded) else {
            return json!({"ok": false, "proof": {"reason": "code_api_invalid_schema"}});
        };
        let mut without_name = Map::new();
        for (k, v) in &definition {
            if k != "name" {
                without_name.insert(k.clone(), v.clone());
            }
        }
        let key = canonical_json(&Value::Object(without_name));
        if !group_names_map.contains_key(&key) {
            group_order.push(key.clone());
            group_def_map.insert(key.clone(), definition);
        }
        group_names_map.entry(key).or_default().push(name);
    }

    for key in &group_order {
        let names = &group_names_map[key];
        let mut definition = group_def_map[key].clone();
        if names.len() > 1 {
            definition.remove("name");
            definition.insert(
                "names".into(),
                Value::Array(names.iter().cloned().map(Value::String).collect()),
            );
        }
        let params_val = definition.get("parameters").cloned().unwrap_or(Value::Null);
        let decoded_val = definition
            .get("decoded_result_schema")
            .cloned()
            .unwrap_or(Value::Null);
        let def_json = canonical_json(&Value::Object(definition));
        let names_union = names
            .iter()
            .map(|n| canonical_json(&Value::String(n.clone())))
            .collect::<Vec<_>>()
            .join(" | ");
        lines.push(format!("// {def_json}"));
        lines.push(format!(
            "invoke(name: {names_union}, args: {}): Promise<{}>;",
            render_ts_type(&params_val, 0),
            render_ts_type(&decoded_val, 0),
        ));
    }
    lines.push("}".to_string());
    let documentation = lines.join("\n");
    let mut method_names: Vec<String> = seen.into_iter().collect();
    method_names.sort();
    let api_sha256 = sha256_hex(&documentation);

    json!({
        "ok": true,
        "documentation": documentation,
        "methodNames": method_names,
        "schemaGroupCount": group_order.len(),
        "apiSha256": api_sha256,
    })
}

/// Prepare discovery-mode Tool API entries + preamble for logarithmic token fitting.
pub fn prepare_discovery_code_api(
    catalog: &[Value],
    excluded_names: &HashSet<String>,
    discovery_result_chars: usize,
) -> Value {
    let mut seen: HashSet<String> = HashSet::new();
    let mut index: Vec<(String, String)> = Vec::new();
    let max_desc_len = discovery_result_chars.saturating_sub(2048);

    for tool in catalog {
        let Some(tool_map) = tool.as_object() else {
            return json!({"ok": false, "proof": {"reason": "code_api_non_function_catalog"}});
        };
        if tool_map.get("type").and_then(Value::as_str) != Some("function") {
            return json!({"ok": false, "proof": {"reason": "code_api_non_function_catalog"}});
        }
        let Some(function) = tool_map.get("function").and_then(Value::as_object) else {
            return json!({"ok": false, "proof": {"reason": "code_api_invalid_catalog"}});
        };
        let Some(name) = function.get("name").and_then(Value::as_str) else {
            return json!({"ok": false, "proof": {"reason": "code_api_ambiguous_catalog"}});
        };
        if name.is_empty() || seen.contains(name) {
            return json!({"ok": false, "proof": {"reason": "code_api_ambiguous_catalog"}});
        }
        if excluded_names.contains(name) {
            continue;
        }
        seen.insert(name.to_string());
        let Some(parameters) = function.get("parameters").filter(|p| p.is_object()) else {
            return json!({"ok": false, "proof": {"reason": "code_api_invalid_schema"}});
        };
        let mut descriptor = Map::new();
        descriptor.insert("name".into(), Value::String(name.to_string()));
        descriptor.insert("arguments_schema".into(), parameters.clone());
        if let Some(drs) = tool_map
            .get("decoded_result_schema")
            .filter(|v| !v.is_null())
        {
            match clone_decoded_result_schema(drs) {
                Ok(cloned) => {
                    descriptor.insert("decoded_result_schema".into(), cloned);
                }
                Err(_) => {
                    return json!({"ok": false, "proof": {"reason": "code_api_invalid_schema"}});
                }
            }
        }
        let encoded_desc = canonical_json(&Value::Object(descriptor));
        if encoded_desc.chars().count() > max_desc_len {
            return json!({"ok": false, "proof": {"reason": "code_api_discovery_schema_bound"}});
        }
        let summary: String = function
            .get("description")
            .and_then(Value::as_str)
            .map(|s| s.chars().take(MAX_CODE_API_INDEX_SUMMARY_CHARS).collect())
            .unwrap_or_default();
        index.push((name.to_string(), summary));
    }

    index.sort_by(|a, b| a.0.cmp(&b.0));
    let mut entries: Vec<String> = Vec::new();
    let mut index_bytes = 0usize;
    for (name, summary) in index {
        let row = json!({"name": name, "summary": summary});
        let encoded = canonical_json(&row);
        index_bytes += encoded.len();
        if index_bytes > MAX_CODE_API_BYTES {
            break;
        }
        entries.push(encoded);
    }

    let documentation = concat!(
        "Tool API discovery: argument and declared decoded-result schemas are retrieved on demand. ",
        "catalog.search({query:\"purpose\",limit:4}) returns items with exact ",
        "name, summary and argument-schema hints. Query an item's full name ",
        "to retrieve its complete arguments_schema and optional decoded_result_schema before using ",
        "tools.invoke(name,args). Search describes tool capabilities, not source data. ",
        "Search performs no tool actions. When the method and arguments are ",
        "clear, retrieve its schema and invoke it in the same program. ",
        "Return focused discovery or tools.observe(reason,data) when model ",
        "judgment is needed; then continue with a new program. Branches and ",
        "pagination can depend on actual tool results, not a predeclared plan."
    );

    json!({
        "ok": true,
        "documentation": documentation,
        "entries": entries,
        "methodCount": seen.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_ts_types_with_local_ref() {
        let schema = json!({
            "$defs": {"Item": {"type": "integer"}},
            "type": "object",
            "properties": {
                "ids": {"type": "array", "items": {"$ref": "#/$defs/Item"}},
                "mode": {"enum": ["fast", "deep"]}
            },
            "required": ["ids"],
            "additionalProperties": false
        });
        assert_eq!(
            render_ts_type(&schema, 0),
            r#"{"ids": Array<number | bigint>; "mode"?: "fast" | "deep"}"#
        );
    }
}
