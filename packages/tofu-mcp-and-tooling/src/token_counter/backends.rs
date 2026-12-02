//! Pure-Rust token-counter backend resolution, encoding selection, HF repo map,
//! and Anthropic/Gemini upstream count URL + request-body builders.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::RpcResult;

fn o_series_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bo[134]\b").expect("valid regex"))
}

pub fn encoding_for_model(model: &str) -> &'static str {
    let m = model.to_lowercase();
    if m.contains("gpt-4o") || m.contains("gpt-5") || o_series_re().is_match(&m) {
        "o200k_base"
    } else {
        "cl100k_base"
    }
}

pub fn model_family(model: &str) -> &'static str {
    let m = model.to_lowercase();
    if m.contains("claude") || m.contains("anthropic") {
        "claude"
    } else if m.contains("gemini") {
        "gemini"
    } else if m.contains("deepseek") {
        "deepseek"
    } else if m.contains("qwen") {
        "qwen"
    } else if m.contains("glm") {
        "glm"
    } else if m.contains("doubao") {
        "doubao"
    } else if m.contains("minimax") {
        "minimax"
    } else if m.contains("llama") {
        "llama"
    } else if m.contains("mistral") {
        "mistral"
    } else if m.contains("gpt") || m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4")
    {
        "openai"
    } else {
        "generic"
    }
}

pub fn resolve_backends(model: &str) -> Vec<&'static str> {
    match model_family(model) {
        "claude" => vec!["anthropic_api", "hf", "tiktoken", "heuristic"],
        "gemini" => vec!["gemini_api", "hf", "tiktoken", "heuristic"],
        "deepseek" => vec!["deepseek", "hf", "tiktoken", "heuristic"],
        "qwen" | "glm" | "llama" | "mistral" | "doubao" | "minimax" => {
            vec!["hf", "tiktoken", "heuristic"]
        }
        "openai" => vec!["tiktoken", "heuristic"],
        _ => vec!["tiktoken", "hf", "heuristic"],
    }
}

pub fn op_encoding_for_model(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(encoding_for_model(model).to_owned()))
}

pub fn op_model_family(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(model_family(model).to_owned()))
}

pub fn op_resolve_backends(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    Ok(json!(resolve_backends(model)))
}

pub fn op_force_backend(payload: &Value) -> RpcResult<Value> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let mapped = match name.as_str() {
        "api" | "anthropic" | "anthropic_api" => Some("anthropic_api"),
        "gemini" | "gemini_api" => Some("gemini_api"),
        "deepseek" => Some("deepseek"),
        "hf" | "huggingface" => Some("hf"),
        "tiktoken" => Some("tiktoken"),
        "heuristic" => Some("heuristic"),
        _ => None,
    };
    if let Some(backend) = mapped {
        Ok(json!({"backends": [backend], "unknown": false}))
    } else {
        Ok(json!({"backends": resolve_backends(""), "unknown": true}))
    }
}

const HF_REPO_MAP: &[(&str, &str)] = &[
    ("qwen", "Qwen/Qwen2.5-7B-Instruct"),
    ("qwen3", "Qwen/Qwen2.5-7B-Instruct"),
    ("glm", "THUDM/glm-4-9b-chat"),
    ("doubao", "Qwen/Qwen2.5-7B-Instruct"),
    ("minimax", "Qwen/Qwen2.5-7B-Instruct"),
    ("llama", "meta-llama/Llama-3.1-8B-Instruct"),
    ("mistral", "mistralai/Mistral-7B-Instruct-v0.3"),
    ("claude", "Xenova/claude-tokenizer"),
    ("deepseek", "deepseek-ai/DeepSeek-V3"),
    ("gemini", "google/gemma-2-9b"),
];

pub fn op_hf_resolve_repo(payload: &Value) -> RpcResult<Value> {
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    for &(key, repo) in HF_REPO_MAP {
        if model.contains(key) {
            return Ok(Value::String(repo.to_owned()));
        }
    }
    Ok(Value::Null)
}

pub fn op_anthropic_count_url(payload: &Value) -> RpcResult<Value> {
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    if base_url.is_empty() {
        return Ok(Value::Null);
    }
    let b = base_url.trim_end_matches('/');
    if let Some((root, _)) = b.split_once("/openai/native") {
        return Ok(Value::String(format!(
            "{root}/anthropic/v1/messages/count_tokens"
        )));
    }
    if b.contains("anthropic.com") || b.contains("/anthropic") {
        let out = if b.ends_with("/v1") {
            format!("{b}/messages/count_tokens")
        } else {
            format!("{b}/v1/messages/count_tokens")
        };
        return Ok(Value::String(out));
    }
    Ok(Value::Null)
}

pub fn op_anthropic_count_body(payload: &Value) -> RpcResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let system = payload.get("system");
    let tools = payload.get("tools");

    let mut anth_msgs: Vec<(String, String)> = Vec::new();
    for msg in messages {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        let role = mobj.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let mut txt = match mobj.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => {
                let mut parts: Vec<String> = Vec::new();
                for blk in blocks {
                    let Some(bobj) = blk.as_object() else {
                        continue;
                    };
                    match bobj.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" | "input_text" | "output_text" => {
                            parts.push(
                                bobj.get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            );
                        }
                        "image_url" => parts.push("[image]".to_owned()),
                        "tool_result" => match bobj.get("content") {
                            Some(Value::String(s)) => parts.push(s.clone()),
                            Some(Value::Array(subs)) => {
                                for sb in subs {
                                    if let Some(t) = sb
                                        .as_object()
                                        .and_then(|o| o.get("text"))
                                        .and_then(Value::as_str)
                                    {
                                        parts.push(t.to_owned());
                                    }
                                }
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                }
                parts.join("\n\n")
            }
            _ => String::new(),
        };

        if let Some(tcs) = mobj.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let fn_obj = tc
                    .as_object()
                    .and_then(|o| o.get("function"))
                    .and_then(Value::as_object);
                let name = fn_obj
                    .and_then(|o| o.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let args = fn_obj
                    .and_then(|o| o.get("arguments"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                txt.push_str(&format!("\n[tool_call {name} {args}]"));
            }
        }

        if txt.trim().is_empty() {
            continue;
        }
        anth_msgs.push((role.to_owned(), txt));
    }

    let mut collapsed: Vec<(String, String)> = Vec::new();
    for (role, content) in anth_msgs {
        if let Some(last) = collapsed.last_mut() {
            if last.0 == role {
                last.1.push_str("\n\n");
                last.1.push_str(&content);
                continue;
            }
        }
        collapsed.push((role, content));
    }

    if let Some(first) = collapsed.first() {
        if first.0 != "user" {
            collapsed.insert(0, ("user".to_owned(), "(conversation prefix)".to_owned()));
        }
    }
    if let Some(last) = collapsed.last() {
        if last.0 != "user" {
            collapsed.push(("user".to_owned(), "继续".to_owned()));
        }
    }

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    body.insert(
        "messages".to_owned(),
        Value::Array(
            collapsed
                .into_iter()
                .map(|(r, c)| json!({"role": r, "content": c}))
                .collect(),
        ),
    );
    match system {
        Some(Value::String(s)) if !s.is_empty() => {
            body.insert("system".to_owned(), Value::String(s.clone()));
        }
        Some(Value::Array(arr)) if !arr.is_empty() => {
            let joined: Vec<&str> = arr
                .iter()
                .filter_map(|b| b.as_object())
                .map(|o| o.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect();
            body.insert("system".to_owned(), Value::String(joined.join("\n\n")));
        }
        _ => {}
    }
    if let Some(t) = tools {
        let truthy = match t {
            Value::Null => false,
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            _ => true,
        };
        if truthy {
            body.insert("tools".to_owned(), t.clone());
        }
    }
    Ok(Value::Object(body))
}

pub fn op_gemini_count_url(payload: &Value) -> RpcResult<Value> {
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    if base_url.is_empty() || model.is_empty() {
        return Ok(Value::Null);
    }
    let b = base_url.trim_end_matches('/');
    if b.contains("generativelanguage.googleapis.com") {
        let root = b
            .split_once("/v1beta")
            .map(|(r, _)| r)
            .unwrap_or(b)
            .trim_end_matches('/');
        return Ok(Value::String(format!(
            "{root}/v1beta/models/{model}:countTokens"
        )));
    }
    if b.contains("aiplatform.googleapis.com") {
        let root = b
            .split_once("/v1")
            .map(|(r, _)| r)
            .unwrap_or(b)
            .trim_end_matches('/');
        return Ok(Value::String(format!(
            "{root}/v1/models/{model}:countTokens"
        )));
    }
    if b.contains("/google/v1beta") || b.contains("/google/v1") {
        return Ok(Value::String(format!("{b}/models/{model}:countTokens")));
    }
    Ok(Value::Null)
}

pub fn op_gemini_count_body(payload: &Value) -> RpcResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let system = payload.get("system");

    let mut contents: Vec<Value> = Vec::new();
    for msg in messages {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        let role = mobj.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let gem_role = if role == "user" { "user" } else { "model" };
        let text = match mobj.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => {
                let mut parts: Vec<&str> = Vec::new();
                for blk in blocks {
                    if let Some(bobj) = blk.as_object() {
                        if matches!(
                            bobj.get("type").and_then(Value::as_str),
                            Some("text" | "input_text" | "output_text")
                        ) {
                            parts.push(bobj.get("text").and_then(Value::as_str).unwrap_or(""));
                        }
                    }
                }
                parts.join("\n\n")
            }
            _ => String::new(),
        };
        if text.is_empty() {
            continue;
        }
        contents.push(json!({"role": gem_role, "parts": [{"text": text}]}));
    }

    let mut body = Map::new();
    body.insert("contents".to_owned(), Value::Array(contents));
    match system {
        Some(Value::String(s)) if !s.is_empty() => {
            body.insert(
                "systemInstruction".to_owned(),
                json!({"parts": [{"text": s}]}),
            );
        }
        Some(Value::Array(arr)) if !arr.is_empty() => {
            let joined: Vec<&str> = arr
                .iter()
                .filter_map(|b| b.as_object())
                .map(|o| o.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect();
            body.insert(
                "systemInstruction".to_owned(),
                json!({"parts": [{"text": joined.join("\n\n")}]}),
            );
        }
        _ => {}
    }
    Ok(Value::Object(body))
}
