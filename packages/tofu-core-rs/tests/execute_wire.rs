//! Unified local execution survives final provider preflight and translation.
//! The task catalog remains the authority; this only tests model visibility.

use serde_json::{json, Value};
use std::collections::BTreeSet;
use tofu_core_rs::wire::prepare_request_json;

fn tool(name: &str) -> Value {
    json!({"type": "function", "function": {
        "name": name, "description": "Test tool.",
        "parameters": {"type": "object", "properties": {}}
    }})
}

#[test]
fn all_function_protocols_project_one_execute_at_the_first_legacy_position() {
    let tools = vec![
        tool("alpha"),
        tool("execute_tools"),
        tool("poll"),
        tool("execute_program"),
        tool("omega"),
    ];
    for protocol in ["openai", "anthropic", "responses"] {
        for tier in ["batch", "program"] {
            let request = json!({
                "protocol": protocol, "model": "example-model",
                "base_url": "http://127.0.0.1:9/v1", "api_key": "test",
                "max_tokens": 100, "messages": [{"role": "user", "content": "hello"}],
                "tools": tools,
                "body_extra": {
                    "_executable_tool_catalog": tools,
                    "_tool_search_mode": "off",
                    "_programmatic_tool_calling": "on",
                    "_force_local_programmatic": true,
                    "_programmatic_tier": tier,
                }
            });
            let sealed = prepare_request_json(&request).unwrap();
            assert_eq!(
                sealed.tool_names,
                ["alpha", "execute", "poll", "omega"],
                "{protocol}/{tier}"
            );
            let payload: Value = serde_json::from_slice(&sealed.payload).unwrap();
            let execute = &payload["tools"][1];
            let function = if protocol == "openai" {
                &execute["function"]
            } else {
                execute
            };
            let parameters = if protocol == "anthropic" {
                &function["input_schema"]
            } else {
                &function["parameters"]
            };
            let properties = &parameters["properties"];
            assert!(properties["calls"].is_object());
            assert_eq!(properties["input"]["type"], "string");
            let keys: BTreeSet<&str> = properties
                .as_object()
                .expect("execute parameters expose one object")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, BTreeSet::from(["calls", "input"]));
            assert!(properties.get("code").is_none());
            let description = function["description"].as_str().unwrap();
            assert_eq!(
                description.contains("async JS"),
                tier == "program",
                "{protocol}/{tier}: {description}"
            );
            assert_eq!(
                description.contains("raw JSON batch"),
                tier == "batch",
                "{protocol}/{tier}: {description}"
            );
            let input_desc = parameters["properties"]["input"]["description"]
                .as_str()
                .unwrap();
            assert_eq!(
                input_desc.contains("async JS body"),
                tier == "program",
                "{protocol}/{tier}: {input_desc}"
            );
            assert_eq!(
                input_desc.contains("Raw JSON batch {\"calls\":[...]}"),
                tier == "batch",
                "{protocol}/{tier}: {input_desc}"
            );
        }
    }
}
