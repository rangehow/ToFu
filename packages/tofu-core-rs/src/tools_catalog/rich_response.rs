//! Rich-response tool declaration builder and JSON Schema `$ref` expansion.

use serde_json::{json, Map, Value};

fn expand_schema_refs(val: &Value, defs: &Map<String, Value>) -> Value {
    match val {
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|i| expand_schema_refs(i, defs)).collect())
        }
        Value::Object(obj) => {
            if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
                if let Some(key) = ref_str.rsplit('/').next() {
                    if let Some(target) = defs.get(key) {
                        return expand_schema_refs(target, defs);
                    }
                }
            }
            let mut out = Map::new();
            for (k, v) in obj {
                if matches!(k.as_str(), "$defs" | "$id" | "$schema") {
                    continue;
                }
                out.insert(k.clone(), expand_schema_refs(v, defs));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Build the OpenAI-style function tool declarations for rich-response publishing.
pub fn rich_response_build_tools(raw_schema: &Value) -> Value {
    let empty = Map::new();
    let defs = raw_schema
        .get("$defs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let expanded = expand_schema_refs(raw_schema, defs);
    json!([
        {
            "type": "function",
            "function": {
                "name": "publish_response_file",
                "description": "Publish an existing document or attachment from verified task project roots into an owned durable artifact. Use after generating HTML/Markdown/SVG/text/PDF/ZIP/office files, including self-contained interactive prototypes. A workspace path is not a web URL. Returns verified byte/hash metadata and browser delivery URLs; reference the artifact ID with native open/download actions. Safe preview blocks document scripts by default; script execution is a separate human choice. Multi-file directories are not mounted or dependency-resolved. Never publish private files without user authorization.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "minLength": 1},
                        "title": {"type": "string", "maxLength": 300},
                    },
                    "required": ["path"],
                    "additionalProperties": false,
                },
            },
        },
        {
            "type": "function",
            "function": {
                "name": "publish_response_asset",
                "description": "Publish a PNG/JPEG/WebP/GIF from verified task project roots as an owned durable response image. Use explicitly after run_command image generation. Never publish shell-output paths automatically.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "alt": {"type": "string", "maxLength": 1000},
                    },
                    "required": ["path", "alt"],
                    "additionalProperties": false,
                },
            },
        },
        {
            "type": "function",
            "function": {
                "name": "publish_rich_response",
                "description": "Publish a native interactive workspace: optional stack/grid/tabs layout groups, metric_grid indicators with unknown values and trends, workflow progress and next steps, notice explanations, resource_panel live compute capacity (provider ID from environment_providers/compute_catalog; use connection for an owned connector exposing read-only compute_catalog; for get_queue_resource use provider=queue, connection and exact queue), measured comparison/chart, general data_chart (line/scatter/bar/pie), timing diagram (timeline), table, image gallery, supplied-source citations, server-issued choice_prompt or form_prompt (ask_human free_text/batch), evidence, artifact reference or read-only actions. Prefer native blocks over ASCII diagrams or code-only answers when these components fit the explanation. Data is schema-validated and rendered automatically in this tool card and the artifact panel; retain a concise textual answer as fallback. For inline answers you may also emit the same valid JSON in a tofu-ui fenced block. Only owned same-conversation asset/artifact IDs are permitted. Publish local PNG/JPEG/WebP/GIF through publish_response_asset first; never use workspace paths as image URLs. Relative improvement cannot override failed or unknown acceptance. Citation blocks contain supplied HTTP(S) sources; reference them in prose as [[cite:blockId/sourceId]]. Previews never fetch or claim source verification. choice_prompt/form_prompt only references an existing ask_human interactionId; question/options/answer state come from the owned server turn, never this payload. Use ask_human to create a real question, not invented IDs. Resource panels refresh through the owned task provider connection without model polling; snapshots are historical evidence. No model HTML or JavaScript executes.",
                "parameters": {
                    "type": "object",
                    "properties": {"payload": expanded},
                    "required": ["payload"],
                    "additionalProperties": false,
                },
            },
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_defs_and_emits_three_publish_tools() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": { "item": { "type": "string" } },
            "type": "object",
            "properties": { "a": { "$ref": "#/$defs/item" } }
        });
        let tools = rich_response_build_tools(&schema);
        let arr = tools.as_array().expect("tool array");
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["function"]["name"], "publish_response_file");
        assert_eq!(arr[1]["function"]["name"], "publish_response_asset");
        assert_eq!(arr[2]["function"]["name"], "publish_rich_response");
        assert_eq!(
            arr[2]["function"]["parameters"]["properties"]["payload"]["properties"]["a"]["type"],
            "string"
        );
        assert!(arr[2]["function"]["parameters"]["properties"]["payload"]
            .get("$defs")
            .is_none());
    }
}
