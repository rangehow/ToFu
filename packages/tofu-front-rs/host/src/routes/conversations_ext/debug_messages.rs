//! Read-only approximation from owned transcript evidence. This never calls
//! context providers, reads attachment files, or enters a model route.

use serde_json::{json, Value};
use tofu_core_utils::llm_sanitize::reconstruct_snapshot_messages;
use tofu_tasks_handlers::manager::strip_base64_for_snapshot;
use tofu_tasks_handlers::wave4_pipeline::{
    prepare_and_assemble_assistant_messages, prepare_transform_plan,
};

pub(super) fn reconstruct(raw: &[Value], owner: i64, system_prompt: &str) -> Value {
    let plan = prepare_transform_plan(&json!({
        "raw_messages": raw,
        "config": {"systemPrompt": system_prompt},
        "user_id": owner,
    }));
    let mut prepared = plan["initial_messages"].as_array().unwrap().clone();
    if let (Some(rows), Some(skips)) = (plan["src"].as_array(), plan["skip_flags"].as_array()) {
        for (row, skip) in rows.iter().zip(skips) {
            if skip == true {
                continue;
            }
            match row["role"].as_str() {
                Some("assistant")
                    if row["toolRounds"]
                        .as_array()
                        .is_some_and(|rounds| !rounds.is_empty()) =>
                {
                    let rebuilt = prepare_and_assemble_assistant_messages(&json!({"msg": row}));
                    if let Some(messages) = rebuilt["messages"].as_array() {
                        prepared.extend(messages.iter().cloned());
                    }
                }
                Some("user") => prepared.push(user_message(row)),
                Some("system" | "assistant" | "tool") => prepared.push(row.clone()),
                _ => {}
            }
        }
    }
    let wire = reconstruct_snapshot_messages(&prepared);
    let messages: Vec<Value> = strip_base64_for_snapshot(&wire)
        .into_iter()
        .map(public_message)
        .collect();
    json!({
        "count": messages.len(),
        "messages": messages,
        "approx": true,
        "contextManifest": [],
    })
}

fn user_message(stored: &Value) -> Value {
    let has_images = stored["images"]
        .as_array()
        .is_some_and(|items| !items.is_empty());
    let has_attachments = ["attachments", "videos"].into_iter().any(|field| {
        stored[field]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    });
    if !has_images && !has_attachments {
        return stored.clone();
    }
    let mut message = stored.clone();
    let mut content = match &stored["content"] {
        Value::Array(blocks) => blocks.clone(),
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        _ => Vec::new(),
    };
    if has_images {
        content.push(json!({"type": "image"}));
    }
    if has_attachments {
        content.push(json!({"type": "text", "text": "[Attached media omitted]"}));
    }
    message["content"] = json!(content);
    message
}

/// The shared sanitizer emits API fields including provider replay metadata.
/// Public diagnostics only carry visible text and the model's tool dialogue.
fn public_message(mut value: Value) -> Value {
    let Some(message) = value.as_object_mut() else {
        return Value::Null;
    };
    message.retain(|key, field| {
        matches!(key.as_str(), "content" | "tool_calls")
            || (matches!(key.as_str(), "role" | "name" | "tool_call_id") && field.is_string())
    });
    if let Some(content) = message.get_mut("content") {
        *content = match content {
            Value::String(text) => json!(public_text(text)),
            Value::Array(blocks) => json!(blocks
                .iter()
                .filter_map(|block| match block["type"].as_str() {
                    Some("text") => block["text"].as_str().map(|text| {
                        json!({"type": "text", "text": public_text(text)})
                    }),
                    Some("image_url") => Some(json!({
                        "type": "image_url",
                        "image_url": {"url": block["image_url"]["url"].as_str().unwrap_or("[image omitted]")}
                    })),
                    Some("image" | "input_image") => Some(json!({
                        "type": "image_url", "image_url": {"url": "[image omitted]"}
                    })),
                    _ => None,
                })
                .collect::<Vec<_>>()),
            _ => Value::Null,
        };
    }
    if let Some(Value::Array(calls)) = message.get_mut("tool_calls") {
        for call in calls {
            let function = &call["function"];
            let arguments = function["arguments"]
                .as_str()
                .map_or_else(String::new, |text| {
                    let Ok(mut decoded) = serde_json::from_str::<Value>(text) else {
                        return "[arguments omitted]".to_owned();
                    };
                    redact_arguments(&mut decoded);
                    decoded.to_string()
                });
            *call = json!({
                "id": call["id"].as_str(),
                "type": "function",
                "function": {"name": function["name"].as_str(), "arguments": arguments}
            });
        }
    }
    value
}

fn public_text(text: &str) -> &str {
    let marker = b";base64,";
    if text
        .as_bytes()
        .windows(marker.len())
        .any(|window| window.eq_ignore_ascii_case(marker))
    {
        "[base64 data omitted]"
    } else {
        text
    }
}

fn redact_arguments(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(redact_arguments),
        Value::Object(fields) => {
            for (key, value) in fields {
                let normalized = key.replace(['-', '_'], "").to_ascii_lowercase();
                if matches!(
                    normalized.as_str(),
                    "authorization"
                        | "apikey"
                        | "xapikey"
                        | "accesstoken"
                        | "refreshtoken"
                        | "token"
                        | "password"
                        | "secret"
                        | "clientsecret"
                        | "cookie"
                        | "privatekey"
                ) {
                    *value = json!("[redacted]");
                } else {
                    redact_arguments(value);
                }
            }
        }
        Value::String(text) => {
            let visible = public_text(text);
            if visible != text {
                *text = visible.to_owned();
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_snapshot_hides_media_credentials_and_replay_fields() {
        let snapshot = reconstruct(
            &[
                json!({"role":"user", "content":[
                    {"type":"text","text":"visible"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,HIDDEN_IMAGE"}},
                    {"type":"image","source":{"data":"HIDDEN_NATIVE_IMAGE"}},
                    {"type":"text","text":"before DATA:image/png;BASE64,HIDDEN_INLINE"}
                ], "settings": {"secret":"HIDDEN_SETTING"}}),
                json!({"role":"assistant", "tool_calls":[{
                    "id":"tool-1","type":"function",
                    "function":{"name":"lookup","arguments":r#"{"query":"visible","api_key":"HIDDEN_KEY"}"#}
                }], "reasoning_content":"HIDDEN_REASONING", "thinking_signature":"HIDDEN_SIGNATURE"}),
                json!({"role":"tool", "tool_call_id":"tool-1", "content":"visible result"}),
                json!({"role":"assistant", "content":"visible answer", "_responses_items":["HIDDEN_REPLAY"]}),
            ],
            11,
            "  owner system prompt  ",
        );
        assert_eq!(
            snapshot["messages"][0],
            json!({"role":"system","content":"owner system prompt"})
        );
        assert_eq!(snapshot["approx"], true);
        assert_eq!(snapshot["contextManifest"], json!([]));
        assert_eq!(
            snapshot["count"],
            snapshot["messages"].as_array().unwrap().len()
        );
        let serialized = snapshot.to_string();
        assert!(serialized.contains("visible result"));
        assert!(serialized.contains("visible answer"));
        assert!(serialized.contains("[base64 image, "));
        assert!(serialized.contains("[image omitted]"));
        assert!(serialized.contains("[redacted]"));
        assert!(!serialized.contains("HIDDEN_"), "{snapshot}");
    }
}
