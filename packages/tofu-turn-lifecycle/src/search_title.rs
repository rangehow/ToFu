//! Conversation search-index text extraction (`packages/tofu-front-rs/host/src/routes/conversations.rs`)
//! and LLM conversation title helpers (`packages/tofu-front-rs/host/src/routes/conversations.rs`).

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::text::split_lines;

pub const TITLE_MAX_CHARS: usize = 60;

pub const STATIC_THINKING_MODELS_TO_EXCLUDE: &[&str] = &[
    "o3",
    "o4-mini",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "deepseek-v4-pro",
    "deepseek-v4-flash",
    "deepseek-flash",
    "glm-4.7",
    "kimi-k3",
    "kimi-k2.7-code",
    "kimi-k2.7-code-highspeed",
    "kimi-k2.6",
    "qwen3-vl-plus",
    "gemini-3.1-pro-preview",
    "gemini-2.5-pro",
    "gemini-3.8-flash",
    "gemini-3.7-flash",
    "grok-4.20",
];

const SYSTEM_PROMPT_BASE: &str = "\
You write a concise, information-dense title for a chat conversation, shown in a narrow sidebar. The reader must grasp what this specific conversation is about at a glance, without opening it.\n\
Rules:\n\
- Lead with the concrete subject: the specific topic, task, or question — name the actual thing involved (the technology, file, error, concept, or goal), not a vague category.\n\
- Be specific enough to tell this conversation apart from similar ones. Prefer \"Fix CORS error in Flask login\" over \"Debugging help\"; prefer \"对比 Rust 与 Go 并发模型\" over \"技术问题\".\n\
- Pack in the distinguishing detail, but stay scannable. Omit filler words, greetings, and pleasantries (\"help me\", \"请问\", \"如何\").\n\
{length_rule}\n\
{lang_rule}\n\
- No trailing punctuation. Do NOT wrap the title in quotes. Do NOT add a prefix like \"Title:\". Output ONLY the title text.";

const LANG_RULE_DEFAULT: &str =
    "- Use the SAME language as the user's message (Chinese title for a Chinese conversation, English for English).";
const WORD_LENGTH_RULE: &str = "- Keep it to roughly 3-7 words — tight but complete.";
const LENGTH_RULE_DEFAULT: &str = "- Keep it short: about 3-7 words, or 6-16 characters for CJK.";

fn re_notranslate() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?(?:notranslate|nt)>").expect("valid regex"))
}

fn re_system_reminder() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").expect("valid regex")
    })
}

fn re_title_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?im)^\s*(?:title|标题)\s*[:：]\s*").expect("valid regex"))
}

/// Extract plain text from a messages list (or raw JSON string) for full-text search indexing.
pub fn build_search_text(messages: &Value) -> String {
    let parsed_owned;
    let list = match messages {
        Value::String(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(v) => {
                parsed_owned = v;
                parsed_owned.as_array()
            }
            Err(_) => return String::new(),
        },
        Value::Array(arr) => Some(arr),
        _ => None,
    };
    let Some(arr) = list else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for msg in arr {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        if let Some(content) = obj.get("content") {
            match content {
                Value::Array(items) => {
                    for item in items {
                        if let Some(s) = item.as_str() {
                            parts.push(s.to_owned());
                        } else if let Some(m) = item.as_object() {
                            let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                            parts.push(text.to_owned());
                        }
                    }
                }
                Value::String(s) if !s.is_empty() => parts.push(s.clone()),
                _ => {}
            }
        }
        for key in ["thinking", "translatedContent", "originalContent"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                if !s.is_empty() {
                    parts.push(s.to_owned());
                }
            }
        }
    }
    parts.join("\n")
}

/// Extract plain user-visible text from one message dict (mirrors `title_gen._msg_text`).
pub fn msg_text(msg: &Value, prefer_original: bool) -> String {
    let Some(obj) = msg.as_object() else {
        return String::new();
    };
    let mut content = obj.get("content");
    if prefer_original {
        if let Some(orig) = obj.get("originalContent").and_then(Value::as_str) {
            if !orig.trim().is_empty() {
                content = obj.get("originalContent");
            }
        }
    }
    let raw = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                if let Some(s) = block.as_str() {
                    if !s.is_empty() {
                        parts.push(s);
                    }
                } else if let Some(bobj) = block.as_object() {
                    let kind = bobj.get("type");
                    let ok = match kind {
                        None | Some(Value::Null) => true,
                        Some(Value::String(t)) if t == "text" || t == "output_text" => true,
                        _ => false,
                    };
                    if ok {
                        if let Some(t) = bobj.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                parts.push(t);
                            }
                        }
                    }
                }
            }
            parts.join("\n")
        }
        _ => return String::new(),
    };
    let s1 = re_notranslate().replace_all(&raw, "");
    let s2 = re_system_reminder().replace_all(&s1, "");
    s2.trim().to_owned()
}

fn truncate_with_ellipsis(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_owned()
    } else {
        let mut s: String = text.chars().take(max_chars).collect();
        s.push('\u{2026}');
        s
    }
}

pub fn fallback_title(messages: &Value) -> String {
    let Some(arr) = messages.as_array() else {
        return "Untitled".to_owned();
    };
    for msg in arr {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = msg_text(msg, true);
        if !text.is_empty() {
            return truncate_with_ellipsis(&text, TITLE_MAX_CHARS);
        }
    }
    "Untitled".to_owned()
}

pub fn first_user_text(messages: &Value, max_chars: usize) -> String {
    let Some(arr) = messages.as_array() else {
        return String::new();
    };
    for msg in arr {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = msg_text(msg, true);
        if !text.is_empty() {
            return truncate_with_ellipsis(&text, max_chars);
        }
    }
    String::new()
}

pub fn clean_title(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = re_title_label().replace_all(trimmed, "");
    let lines: Vec<&str> = split_lines(&stripped)
        .into_iter()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let joined = lines.join(" ");
    let wrap_chars: &[char] = &[
        '"', '\u{201c}', '\u{201d}', '\'', '`', '「', '」', '《', '》',
    ];
    let mut title = joined.trim().trim_matches(wrap_chars).trim().to_owned();
    if title.chars().count() > TITLE_MAX_CHARS {
        let prefix: String = title.chars().take(TITLE_MAX_CHARS).collect();
        title = format!("{}\u{2026}", prefix.trim_end());
    }
    title
}

pub fn title_system_prompt(
    lang: Option<&str>,
    ui_language_names: &HashMap<String, String>,
) -> String {
    let key = lang.unwrap_or("").to_lowercase();
    let forced_name = ui_language_names.get(&key);
    let lang_rule = match forced_name {
        Some(name) => {
            format!("- Write the title in {name}, regardless of the conversation's language.")
        }
        None => LANG_RULE_DEFAULT.to_owned(),
    };
    let length_rule = match key.as_str() {
        "zh" => "- Keep it to roughly 6-16 Chinese characters — tight but complete.",
        "ja" => "- Keep it to roughly 8-20 Japanese characters — tight but complete.",
        "ko" => "- Keep it to roughly 8-20 Korean characters — tight but complete.",
        _ if forced_name.is_some() => WORD_LENGTH_RULE,
        _ => LENGTH_RULE_DEFAULT,
    };
    SYSTEM_PROMPT_BASE
        .replace("{length_rule}", length_rule)
        .replace("{lang_rule}", &lang_rule)
}

pub fn thinking_models_from_templates(templates: &[Value]) -> Vec<String> {
    let mut result = BTreeSet::new();
    for template in templates {
        if let Some(recipes) = template.get("offering_recipes").and_then(Value::as_array) {
            for row in recipes {
                let model_id = row.get("model_id").and_then(Value::as_str).unwrap_or("");
                if model_id.is_empty() {
                    continue;
                }
                if let Some(caps) = row.get("capabilities").and_then(Value::as_array) {
                    let has_cheap = caps.iter().any(|c| c.as_str() == Some("cheap"));
                    let has_thinking = caps.iter().any(|c| c.as_str() == Some("thinking"));
                    if has_cheap && has_thinking {
                        result.insert(model_id.to_owned());
                    }
                }
            }
        }
    }
    result.into_iter().collect()
}

pub fn prepare_title_prompt(
    messages: &Value,
    lang: Option<&str>,
    ui_language_names: &HashMap<String, String>,
) -> Value {
    let Some(arr) = messages.as_array() else {
        return json!({"has_user": false, "fallback": "Untitled"});
    };
    if arr.is_empty() {
        return json!({"has_user": false, "fallback": "Untitled"});
    }
    let mut first_user = String::new();
    let mut first_assistant = String::new();
    for msg in arr {
        let Some(role) = msg.get("role").and_then(Value::as_str) else {
            continue;
        };
        if role == "user" && first_user.is_empty() {
            first_user = msg_text(msg, true);
        } else if role == "assistant" && first_assistant.is_empty() {
            first_assistant = msg_text(msg, true);
        }
        if !first_user.is_empty() && !first_assistant.is_empty() {
            break;
        }
    }
    if first_user.is_empty() {
        return json!({"has_user": false, "fallback": fallback_title(messages)});
    }
    let has_chinese = first_user
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c) || ('\u{3400}'..='\u{4dbf}').contains(&c));
    let user_snip: String = first_user.chars().take(1500).collect();
    let mut parts = vec![format!("User: {user_snip}")];
    if !first_assistant.is_empty() {
        let asst_snip: String = first_assistant.chars().take(800).collect();
        parts.push(format!("Assistant: {asst_snip}"));
    }
    let convo = parts.join("\n\n");
    let sys_prompt = title_system_prompt(lang, ui_language_names);
    json!({
        "has_user": true,
        "user_chars": first_user.chars().count(),
        "has_assistant": !first_assistant.is_empty(),
        "source_has_chinese": has_chinese,
        "prompt_messages": [
            {"role": "system", "content": sys_prompt},
            {"role": "user", "content": format!("Conversation:\n\n{convo}\n\nTitle:")},
        ]
    })
}

pub fn evaluate_title_output(
    raw: &str,
    finish_reason: &str,
    completion_tokens: i64,
    reasoning_tokens: i64,
) -> Value {
    let raw_stripped = raw.trim();
    let raw_lines: Vec<&str> = split_lines(raw_stripped)
        .into_iter()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let raw_line_count = raw_lines.len();
    let title = clean_title(raw);
    let mut reasons: Vec<String> = Vec::new();
    if finish_reason == "length" {
        reasons.push(format!(
            "model hit max_tokens ceiling (completion={completion_tokens}, reasoning={reasoning_tokens})"
        ));
    }
    let title_chars = title.chars().count();
    let raw_stripped_chars = raw_stripped.chars().count();
    if raw_line_count >= 2 && !title.is_empty() && title_chars + 2 < raw_stripped_chars {
        let dropped: Vec<&str> = raw_lines.iter().skip(1).take(3).copied().collect();
        let dropped_repr = format!(
            "[{}]",
            dropped
                .iter()
                .map(|s| crate::text::py_repr_str(s))
                .collect::<Vec<_>>()
                .join(", ")
        );
        reasons.push(format!(
            "_clean_title dropped {} extra non-empty line(s): {dropped_repr}",
            raw_line_count - 1
        ));
    }
    if !title.is_empty() && title_chars <= 3 && raw_line_count <= 1 {
        reasons.push(format!(
            "model produced a title <=3 chars long (title={})",
            crate::text::py_repr_str(&title)
        ));
    }
    if title.is_empty() {
        reasons.push("cleaned title is empty".to_owned());
    }
    json!({
        "title": title,
        "raw_stripped": raw_stripped,
        "raw_line_count": raw_line_count,
        "suspicious_reasons": reasons,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_text_extracts_user_and_assistant_fields_and_parses_json_strings() {
        let msgs = json!([
            {"role": "system", "content": "ignore"},
            {"role": "user", "content": "translated", "originalContent": "原始问题"},
            {"role": "assistant", "content": ["plain", {"text": "answer"}], "thinking": "thought", "translatedContent": "回答"}
        ]);
        let expected = "translated\n原始问题\nplain\nanswer\nthought\n回答";
        assert_eq!(build_search_text(&msgs), expected);
        assert_eq!(build_search_text(&json!(msgs.to_string())), expected);
        assert_eq!(build_search_text(&json!("{invalid json")), "");
        assert_eq!(build_search_text(&json!(42)), "");
    }

    #[test]
    fn msg_text_fallback_title_prompt_templates_and_title_evaluation_work() {
        // msg_text strips <notranslate>/<nt> and <system-reminder>, prefers originalContent when requested.
        let m = json!({
            "role": "user",
            "content": "translated",
            "originalContent": "<notranslate>Rust</notranslate> <system-reminder>secret</system-reminder> parser"
        });
        assert_eq!(msg_text(&m, true), "Rust  parser");
        assert_eq!(msg_text(&m, false), "translated");

        let block_msg = json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "text": "ignored"},
                {"type": "output_text", "text": "world"}
            ]
        });
        assert_eq!(msg_text(&block_msg, true), "hello\nworld");

        assert_eq!(fallback_title(&json!([])), "Untitled");
        let long_user = json!([{"role": "user", "content": "a".repeat(80)}]);
        let fb = fallback_title(&long_user);
        assert_eq!(fb.chars().count(), TITLE_MAX_CHARS + 1);
        assert!(fb.ends_with('…'));
        assert_eq!(
            first_user_text(&long_user, 10),
            format!("{}…", "a".repeat(10))
        );

        // clean_title merges lines, strips labels/quotes, truncates over TITLE_MAX_CHARS.
        assert_eq!(
            clean_title("Title:\n「跨\n设备协同状态同步」"),
            "跨 设备协同状态同步"
        );
        assert_eq!(clean_title("标题： \"Fix CORS\""), "Fix CORS");
        let overlong = clean_title(&"w".repeat(80));
        assert_eq!(overlong.chars().count(), TITLE_MAX_CHARS + 1);
        assert!(overlong.ends_with('…'));

        // title_system_prompt respects language overrides and CJK length rules.
        let langs = HashMap::from([
            ("zh".to_owned(), "Chinese".to_owned()),
            ("fr".to_owned(), "French".to_owned()),
        ]);
        assert!(title_system_prompt(Some("zh"), &langs).contains("6-16 Chinese characters"));
        assert!(title_system_prompt(Some("fr"), &langs).contains("Write the title in French"));
        assert!(title_system_prompt(None, &langs).contains("SAME language"));

        // thinking_models_from_templates selects only cheap+thinking models, deduplicated & sorted.
        let templates = vec![json!({
            "offering_recipes": [
                {"model_id": "m-b", "capabilities": ["cheap", "thinking"]},
                {"model_id": "m-a", "capabilities": ["cheap", "thinking"]},
                {"model_id": "m-only-cheap", "capabilities": ["cheap"]}
            ]
        })];
        assert_eq!(
            thinking_models_from_templates(&templates),
            vec!["m-a".to_owned(), "m-b".to_owned()]
        );

        // prepare_title_prompt & evaluate_title_output
        assert_eq!(
            prepare_title_prompt(&json!([]), None, &langs)["has_user"],
            false
        );
        let prep = prepare_title_prompt(
            &json!([
                {"role": "user", "content": "对比 Rust 与 Go 并发"},
                {"role": "assistant", "content": "核心区别如下"}
            ]),
            Some("zh"),
            &langs,
        );
        assert_eq!(prep["has_user"], true);
        assert_eq!(prep["has_assistant"], true);
        assert_eq!(prep["source_has_chinese"], true);

        let eval_bad = evaluate_title_output("Hi", "length", 10, 8);
        assert_eq!(eval_bad["suspicious_reasons"].as_array().unwrap().len(), 2);
        let eval_empty = evaluate_title_output("   ", "stop", 1, 0);
        assert_eq!(
            eval_empty["suspicious_reasons"],
            json!(["cleaned title is empty"])
        );
        let eval_ok = evaluate_title_output("Fix CORS error in login", "stop", 5, 0);
        assert_eq!(eval_ok["suspicious_reasons"], json!([]));
    }
}
