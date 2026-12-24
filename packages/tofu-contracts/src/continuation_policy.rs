//! Policy fields preserved by an authorized deferred conversation turn.

use serde_json::{json, Map, Value};

pub const CONTINUATION_TOOL_CHOICES: [&str; 10] = [
    "projectPath",
    "searchMode",
    "fetchEnabled",
    "codeExecEnabled",
    "browserEnabled",
    "browserClientId",
    "imageGenEnabled",
    "memoryEnabled",
    "autoTranslate",
    "uiLang",
];

pub const CONTINUATION_POLICY_KEYS: [&str; 21] = [
    "model",
    "preset",
    "modelRef",
    "preferredProviderId",
    "routing",
    "thinkingDepth",
    "thinkingEnabled",
    "maxTokens",
    "temperature",
    "systemPrompt",
    "systemPromptMode",
    "systemPromptBlocks",
    "chatMode",
    "delegateMode",
    "schedulerEnabled",
    "projectPaths",
    "readOnlyPaths",
    "tools",
    "cache",
    "responses",
    "compaction",
];

pub const PREFERENCE_BLOCKS: [&str; 4] = ["tools", "cache", "responses", "compaction"];

pub fn capture_continuation_policy(config: &Value) -> Value {
    let Some(map) = config.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for key in CONTINUATION_POLICY_KEYS {
        if let Some(val) = map.get(key) {
            if !PREFERENCE_BLOCKS.contains(&key) || val.is_object() {
                out.insert(key.to_owned(), val.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn extract_continuation_tools_config(parent_config: &Value) -> Value {
    let mut out = Map::new();
    if let Some(parent_map) = parent_config.as_object() {
        for key in CONTINUATION_TOOL_CHOICES {
            if let Some(val) = parent_map.get(key) {
                out.insert(key.to_owned(), val.clone());
            }
        }
    }
    if let Value::Object(policy) = capture_continuation_policy(parent_config) {
        for (k, v) in policy {
            out.insert(k, v);
        }
    }
    Value::Object(out)
}
