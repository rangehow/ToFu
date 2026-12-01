//! Per-turn proactive memory prefetch: plain-text extraction, confidence gates,
//! tool-identifier role fit, and `<relevant_memories>` evidence block rendering.
//!
//! Pure-Rust owner replacing `lib/memory/prefetch/{_query,_run,_inject}.py` logic.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::contracts::lesson_trust_class;
use crate::frontmatter::value_to_py_str;
use crate::redact::redact_secret_shapes;
use crate::tokenize::tokenize;

pub const PREFETCH_BM25_TOP_N: usize = 20;
pub const PREFETCH_MAX_INJECTED: usize = 2;
pub const PREFETCH_MAX_TOKENS: usize = 1_500;
pub const PREFETCH_MAX_BYTES: usize = 6_000;
pub const PREFETCH_RECENT_TURNS_K: usize = 3;
pub const MAX_QUERY_CHARS: usize = 4_000;
pub const RELEVANT_MEMORIES_TAG: &str = "<relevant_memories>";

static IMAGE_HELPER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\[image ref: /api/images/[^\n]*? — call inspect_image with path="[^"\n]+" to zoom/crop the original\]"#,
    )
    .expect("valid IMAGE_HELPER_RE")
});

static SYSTEM_REMINDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").expect("valid SYSTEM_REMINDER_RE")
});

static CONTEXT_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<!--\s*tofu-context:([^:>\s]+):start\s*-->").expect("valid CONTEXT_START_RE")
});

static SPECIFIC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:[\w.-]+/)+[\w.-]+|\b[\w-]+\.(?:py|js|ts|tsx|jsx|java|go|rs|cpp|h|md|json|ya?ml|toml)\b|\b[A-Za-z][A-Za-z0-9]*(?:_[A-Za-z0-9_]+)+\b|\b[A-Za-z][a-z0-9]+[A-Z][A-Za-z0-9]*\b|[A-Z]{2,}[-_]?[0-9]{2,}|(?i:(?:HTTP|ERR(?:OR)?)[-_ ]?[0-9]{3,})",
    )
    .expect("valid SPECIFIC_RE")
});

static TOOL_IDENTIFIER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[a-z][a-z0-9]*(?:_[a-z0-9]+)+\b").expect("valid TOOL_IDENTIFIER_RE")
});

/// Strip `<!-- tofu-context:<id>:start -->...<!-- tofu-context:<id>:end -->` blocks
/// in linear time without regex backreferences.
pub fn strip_context_sections(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(cap) = CONTEXT_START_RE.captures(&text[cursor..]) else {
            out.push_str(&text[cursor..]);
            break;
        };
        let full = cap.get(0).expect("group 0");
        let id = cap.get(1).expect("group 1").as_str();
        let abs_start = cursor + full.start();
        let search_from = cursor + full.end();
        let end_pattern = format!(r"<!--\s*tofu-context:{}:end\s*-->", regex::escape(id));
        let end_re = Regex::new(&end_pattern).expect("escaped end pattern");
        if let Some(end_match) = end_re.find(&text[search_from..]) {
            out.push_str(&text[cursor..abs_start]);
            cursor = search_from + end_match.end();
        } else {
            out.push_str(&text[cursor..search_from]);
            cursor = search_from;
        }
    }
    out
}

/// Extract a message's user-visible plain text, stripping tool/image blocks,
/// owned context sections, image helper notices, and `<system-reminder>` blocks.
pub fn msg_plain_text(msg: &Map<String, Value>) -> String {
    let content = msg.get("_authoredUserText").or_else(|| msg.get("content"));
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let mut parts: Vec<&str> = Vec::new();
            for block in blocks {
                let Some(obj) = block.as_object() else {
                    continue;
                };
                let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if btype == "text" || btype == "output_text" {
                    let t = obj.get("text").and_then(Value::as_str).unwrap_or("");
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
            }
            parts.join("\n")
        }
        _ => return String::new(),
    };
    let s1 = strip_context_sections(&text);
    let s2 = IMAGE_HELPER_RE.replace_all(&s1, "");
    SYSTEM_REMINDER_RE.replace_all(&s2, "").into_owned()
}

/// Assemble a compact `[role] text` transcript capped at `max_chars`.
pub fn build_recent_turns_text(
    entries: &[(String, String)],
    k: usize,
    exclude_last_user: bool,
    max_chars: usize,
) -> String {
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    let mut skipped_last_user = !exclude_last_user;
    for (role, text) in entries.iter().rev() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !skipped_last_user && role == "user" {
            skipped_last_user = true;
            continue;
        }
        pairs.push((role.as_str(), trimmed));
        if pairs.len() >= 2 * k {
            break;
        }
    }
    pairs.reverse();

    let mut buf: Vec<String> = Vec::new();
    let mut total: usize = 0;
    for (role, text) in pairs {
        let line = format!("[{role}] {text}");
        let line_len = line.chars().count();
        if total + line_len > max_chars {
            let remain = max_chars.saturating_sub(total);
            if remain > 100 {
                let prefix: String = line.chars().take(remain).collect();
                buf.push(format!("{prefix}…"));
            }
            break;
        }
        buf.push(line);
        total += line_len + 1;
    }
    buf.join("\n\n")
}

pub fn metadata_text(memory: &Map<String, Value>) -> String {
    let name = memory
        .get("name")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let description = memory
        .get("description")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let trigger = memory
        .get("trigger")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let tags = memory
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(value_to_py_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    format!("{name} {description} {trigger} {tags}")
        .trim()
        .to_string()
}

pub fn tool_identifiers(memory: &Map<String, Value>) -> Vec<String> {
    let meta = metadata_text(memory);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in TOOL_IDENTIFIER_RE.find_iter(&meta) {
        let s = m.as_str().to_string();
        if seen.insert(s.clone()) {
            out.push(s);
        }
    }
    out
}

pub fn extract_todo_identifiers(todos: &[Value]) -> Vec<String> {
    let mut values = Vec::new();
    for row in todos {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let text = obj
            .get("content")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .or_else(|| obj.get("text").filter(|v| !v.is_null()))
            .map(value_to_py_str)
            .unwrap_or_default();
        for m in SPECIFIC_RE.find_iter(&text) {
            values.push(m.as_str().to_string());
            if values.len() >= 12 {
                return values;
            }
        }
    }
    values
}

pub fn confidence(query: &str, memory: &Map<String, Value>) -> (bool, String, usize) {
    let meta = metadata_text(memory);
    let q_tokens: HashSet<String> = tokenize(query).into_iter().collect();
    let m_tokens: HashSet<String> = tokenize(&meta).into_iter().collect();
    let overlap = q_tokens.intersection(&m_tokens).count();
    let meta_lower = meta.to_lowercase();
    for m in SPECIFIC_RE.find_iter(query) {
        let hit = m.as_str();
        if meta_lower.contains(&hit.to_lowercase()) {
            return (true, format!("exact_identifier:{hit}"), overlap);
        }
    }
    if overlap >= 2 {
        return (true, format!("distinct_token_overlap:{overlap}"), overlap);
    }
    (false, format!("low_confidence_overlap:{overlap}"), overlap)
}

pub fn trust_line(memory: &Map<String, Value>) -> String {
    let prov = memory.get("provenance").and_then(Value::as_object);
    let source = prov
        .and_then(|p| p.get("source_class"))
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let trust = lesson_trust_class(memory);
    let mut detail = if source.is_empty() {
        "unrecorded source".to_string()
    } else {
        source.replace('_', " ")
    };
    if prov
        .and_then(|p| p.get("verified_by"))
        .is_some_and(|v| !v.is_null() && v.as_str() != Some("") && v != &Value::Bool(false))
    {
        detail.push_str(", confirmed by an accepted result");
    }
    let repeats = memory
        .get("recurrences")
        .and_then(Value::as_object)
        .map(Map::len)
        .unwrap_or(0);
    if repeats > 0 {
        detail.push_str(&format!(", mistake repeated {repeats}x"));
    }
    let at: String = prov
        .and_then(|p| p.get("at"))
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default()
        .chars()
        .take(10)
        .collect();
    let date_suffix = if at.is_empty() {
        String::new()
    } else {
        format!(", {at}")
    };
    format!("- trust: {trust} ({detail}{date_suffix})\n")
}

pub fn render_relevant_memories_block(
    selected_memories: &[Map<String, Value>],
    openers: &HashSet<String>,
    max_bytes: usize,
    max_tokens: usize,
) -> String {
    let header = "The following memories were pre-selected as likely relevant to \
what you're doing in this turn. Read them BEFORE taking action — \
they may warn you about traps you previously hit or remind you of \
project conventions you previously established. If a memory turns \
out not to apply, just ignore it. Each trust line says who stands \
behind it: owner-stated or verified by the owner, or inferred (an \
agent's report; check it before relying on it).";

    let estimate_tokens = |text: &str| -> usize { text.chars().count().div_ceil(4) };
    let mut chunks: Vec<String> = Vec::new();
    let mut total = header.chars().count() + RELEVANT_MEMORIES_TAG.len() * 2 + 200;
    let has_search = openers.contains("search_memories");
    let has_read = openers.contains("read_files");
    let by_id = has_search && !has_read;

    for m in selected_memories {
        let name = redact_secret_shapes(m.get("name").and_then(Value::as_str).unwrap_or(""));
        let desc = redact_secret_shapes(m.get("description").and_then(Value::as_str).unwrap_or(""));
        let body = redact_secret_shapes(m.get("body").and_then(Value::as_str).unwrap_or("").trim());
        let scope = m.get("scope").and_then(Value::as_str).unwrap_or("project");
        let fp = m.get("filepath").and_then(Value::as_str).unwrap_or("");
        let id = m.get("id").and_then(Value::as_str).unwrap_or("");
        let locator = if by_id {
            format!("- id: {id}\n")
        } else {
            format!("- path: {fp}\n")
        };
        let tline = trust_line(m);
        let chunk = format!(
            "### memory: {name}\n- scope: {scope}\n{tline}- description: {desc}\n{locator}\n{body}"
        );
        let mut candidate_parts = vec![header.to_string()];
        candidate_parts.extend(chunks.iter().cloned());
        candidate_parts.push(chunk.clone());
        let projected = total + chunk.chars().count();
        if projected > max_bytes || estimate_tokens(&candidate_parts.join("\n\n")) > max_tokens {
            let pointer = if has_read {
                format!("- path: {fp}  (body omitted — read with read_files if needed)")
            } else if has_search && !id.is_empty() {
                format!(
                    "- id: {id}  (body omitted — open with search_memories(memory_id=\"{id}\"))"
                )
            } else {
                continue;
            };
            let chunk_short =
                format!("### memory: {name}\n{tline}- description: {desc}\n{pointer}");
            let mut short_parts = vec![header.to_string()];
            short_parts.extend(chunks.iter().cloned());
            short_parts.push(chunk_short.clone());
            if total + chunk_short.chars().count() > max_bytes
                || estimate_tokens(&short_parts.join("\n\n")) > max_tokens
            {
                break;
            }
            total += chunk_short.chars().count();
            chunks.push(chunk_short);
            continue;
        }
        total += chunk.chars().count();
        chunks.push(chunk);
    }

    if chunks.is_empty() {
        return String::new();
    }
    let body = chunks.join("\n\n");
    format!("{RELEVANT_MEMORIES_TAG}\n{header}\n\n{body}\n</relevant_memories>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_context_sections_and_system_reminders() {
        let mut msg = Map::new();
        msg.insert(
            "content".into(),
            json!("hello <!-- tofu-context:user_context:start -->secret<!-- tofu-context:user_context:end --> <system-reminder>hi</system-reminder> world"),
        );
        assert_eq!(msg_plain_text(&msg), "hello   world");
    }

    #[test]
    fn confidence_detects_exact_identifier_and_overlap() {
        let mut mem = Map::new();
        mem.insert("name".into(), json!("parser-state-rollback"));
        mem.insert(
            "description".into(),
            json!("ParserState rollback rule in lib/parser/state.py"),
        );
        mem.insert("tags".into(), json!(["parser", "rollback"]));
        let (keep, reason, _) = confidence("fix ParserState in lib/parser/state.py", &mem);
        assert!(keep);
        assert!(reason.starts_with("exact_identifier:"));
    }
}
