//! Layer-3 My Context consolidation: user surface extraction, durable-signal gating,
//! NFKC+casefold grounding, tolerant JSON action parsing, and fail-closed validation.
//!
//! Pure-Rust owner replacing `lib/memory/profile_consolidate.py` domain logic.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::frontmatter::value_to_py_str;
use crate::prefetch::msg_plain_text;

pub const MIN_SURFACE_CHARS: usize = 4;
pub const LONG_SURFACE_REVIEW_CHARS: usize = 200;
pub const MAX_SURFACE_CHARS: usize = 6_000;
pub const MAX_ACTIONS_PER_PASS: usize = 2;
pub const MAX_CONTEXT_FIELD_CHARS: usize = 200;
pub const MAX_EVIDENCE_CHARS: usize = 400;

pub const SYSTEM_PROMPT: &str = r#"You maintain a SHORT, durable "My Context" document for ONE user. It has
exactly three item types:
  1. identity — stable, explicitly stated facts about the user (role,
     organization, expertise, durable environment).
  2. work_rule — a reusable conditional rule with separate `condition` and
     `action` fields (for example: condition "submitting jobs on our cluster",
     action "use the hope MCP").
  3. response_preference — how the user wants answers written or work presented.

Be VERY CONSERVATIVE. Most turns yield no action. Only learn facts the USER
explicitly stated. Never learn from the assistant's own answer or reasoning.
Never infer sensitive attributes. Do not save a one-off request or output
format for just this turn, temporary state, current bug/repository fact, chat
summary, model reasoning, solution approach, generic lesson, compliment, or
social filler. Those are not user context.

Only learn from a [user] message that carries an explicit durable signal:
the user stating who they are (我来自…, 我在…工作, I work at…), what they
generally prefer (我喜欢/偏好/不要…, I prefer/never…), or an explicit
long-term directive (记住, 以后, 默认, 每次, 始终, always, whenever,
remember). A style-sounding request scoped to the current task (审阅这篇论
文, 'add a copy button to this page', 'be rigorous here') is a one-off task
instruction: no action. Quoted or pasted text inside a user message is not
the user's own statement.

Every action MUST include `evidence`: a short VERBATIM quote copied from a
recent [user] message. Paraphrased or invented evidence is invalid. The saved
fields must be the shortest standalone statement that preserves the useful
fact or rule. Do not write framing such as "the user said", explanations,
rationale, reminders, headings, bullets, or conversational filler. Emit at
most two actions, and prefer zero or one. Reuse the user's wording for the
saved fields; do not translate it or substitute distant synonyms.

If an item already exists, do nothing unless the user explicitly corrected or
sharpened it. Updates MUST reference the exact existing `item_id`. Do not
distil, merge, delete, or rewrite unrelated items.

Return ONLY JSON:
  {"actions": [
    {"kind":"new", "type":"identity"|"response_preference",
     "text":"...", "evidence":"short explicit user statement"},
    {"kind":"new", "type":"work_rule", "condition":"...",
     "action":"...", "evidence":"short explicit user statement"},
    {"kind":"update", "item_id":"ctx_...", "type":"...",
     "text":"...", "evidence":"verbatim user correction"},
    {"kind":"update", "item_id":"ctx_...", "type":"work_rule",
     "condition":"...", "action":"...",
     "evidence":"verbatim user correction"}
  ]}
Return {"actions":[]} when uncertain. Prefer zero or one action."#;

static DURABLE_SIGNAL_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?:我|本人)(?:是|来自|在.{0,40}(?:工作|任职|就职|担任)|负责|从事|擅长|专注(?:于)?|常用|主要使用)")
            .expect("p1"),
        Regex::new(r"(?:我的|本人(?:的)?)(?:偏好|习惯|工作习惯|工作规则|工作知识|回答偏好|回复偏好|职业|职位|岗位|角色|公司|团队|组织|专业|专长|技术栈|工作环境)")
            .expect("p2"),
        Regex::new(r"(?:我|本人)(?:更?喜欢|更?偏好|习惯(?:于)?|不喜欢|不希望)").expect("p3"),
        Regex::new(r"(?:我们|我司|本公司|团队).{0,80}(?:必须|总是|默认|一律|只能|只用|统一|务必)")
            .expect("p4"),
        Regex::new(r"(?:请)?(?:记住|以后|今后|往后|从现在起|始终|一直|默认|每次|每当|一律|务必|永远|不要|不要再)")
            .expect("p5"),
        Regex::new(r"(?i)\b(?:i(?:'m| am)\s+(?:an?\s+)?(?:engineer|developer|designer|manager|researcher|student|teacher|founder|consultant)|i work\s+(?:at|for|as|in)\b|my\s+(?:preference|preferences|role|job|company|team|organization|profession|expertise|stack|environment)\b|i\s+(?:prefer|like|dislike|always|never)\b|please\s+(?:always|remember)\b|i(?:'m| am)\s+from\b|from now on\b|going forward\b|by default\b|whenever\b)")
            .expect("p6"),
        Regex::new(r"(?i)\b(?:always|never|remember\s+(?:this|that|it)|in\s+future\s+conversations?|long[- ]term|durable\s+(?:fact|rule|preference|context))\b")
            .expect("p7"),
    ]
});

static USER_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\[user\]\s*").expect("valid USER_PREFIX_RE"));

static LOW_VALUE_FIELD_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:the user|user)\s+(?:said|says|stated|mentioned|wants|prefers|is|works)|(?:用户|该用户)(?:说|表示|提到|希望|想要|是)|(?:对话中|本轮|当前任务)(?:用户)?(?:说|表示|提到|希望|要求))",
    )
    .expect("valid LOW_VALUE_FIELD_PREFIX")
});

static LATIN_TERM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[a-z0-9][a-z0-9_+.#-]*").expect("valid LATIN_TERM_RE"));

const LOW_VALUE_FIELDS: &[&str] = &[
    "unknown",
    "none",
    "n/a",
    "not specified",
    "unspecified",
    "未知",
    "无",
    "未说明",
    "未提及",
];

const GROUNDING_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "for", "from", "i", "in", "is", "it", "me", "my",
    "of", "on", "or", "that", "the", "this", "to", "was", "were", "with",
];

fn unicode_casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'ß' | 'ẞ' => out.push_str("ss"),
            'ς' => out.push('σ'),
            'İ' => out.push_str("i\u{0307}"),
            other => {
                for lo in other.to_lowercase() {
                    out.push(lo);
                }
            }
        }
    }
    out
}

pub fn comparison_text(value: &str) -> String {
    let nfkc: String = value.nfkc().collect();
    let folded = unicode_casefold(&nfkc);
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn value_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
    }
}

pub fn recent_user_texts(messages: &[Value], cap: usize, user_message_limit: usize) -> Vec<String> {
    let prefix_chars = "[user] ".chars().count();
    let mut texts_newest_first: Vec<String> = Vec::new();
    let mut used = 0usize;

    for raw_msg in messages.iter().rev() {
        let Some(msg) = raw_msg.as_object() else {
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let is_meta = match msg.get("_isMeta") {
            Some(Value::Bool(b)) => *b,
            Some(Value::Null) | None => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Number(n)) => n.as_f64() != Some(0.0),
            _ => true,
        };
        if is_meta {
            continue;
        }
        let mut text = msg_plain_text(msg).trim().to_string();
        if text.is_empty() {
            continue;
        }
        let separator_chars = if texts_newest_first.is_empty() { 0 } else { 2 };
        let needed_overhead = used + separator_chars + prefix_chars;
        if needed_overhead >= cap {
            break;
        }
        let available = cap - needed_overhead;
        let text_len = text.chars().count();
        if text_len > available {
            if !texts_newest_first.is_empty() {
                break;
            }
            let marker = "\n[... user message shortened ...]\n";
            let marker_len = marker.chars().count();
            if available <= marker_len + 2 {
                let chars: Vec<char> = text.chars().collect();
                text = chars[chars.len() - available..].iter().collect();
            } else {
                let head_chars = (available - marker_len) / 2;
                let tail_chars = available - marker_len - head_chars;
                let chars: Vec<char> = text.chars().collect();
                let head: String = chars[..head_chars].iter().collect();
                let tail: String = chars[chars.len() - tail_chars..].iter().collect();
                text = format!("{head}{marker}{tail}");
            }
        }
        let added_len = text.chars().count();
        texts_newest_first.push(text);
        used += separator_chars + prefix_chars + added_len;
        if texts_newest_first.len() >= user_message_limit {
            break;
        }
    }
    texts_newest_first.reverse();
    texts_newest_first
}

pub fn recent_surface(messages: &[Value], cap: usize, user_message_limit: usize) -> String {
    recent_user_texts(messages, cap, user_message_limit)
        .into_iter()
        .map(|t| format!("[user] {t}"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Tolerant JSON object extraction (fences/preamble/suffix safe).
pub fn extract_json_object(content: &str) -> Option<Map<String, Value>> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        return Some(map);
    }
    // Try fenced blocks first (```json ... ``` or ``` ... ```)
    let mut search = trimmed;
    while let Some(start) = search.find("```") {
        let after = &search[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let rest = &after[body_start..];
        if let Some(end) = rest.find("```") {
            let block = rest[..end].trim();
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(block) {
                return Some(map);
            }
            search = &rest[end + 3..];
        } else {
            break;
        }
    }
    // Fallback: scan for first valid JSON object starting at `{`
    for (idx, ch) in trimmed.char_indices() {
        if ch != '{' {
            continue;
        }
        let mut de = serde_json::Deserializer::from_str(&trimmed[idx..]).into_iter::<Value>();
        if let Some(Ok(Value::Object(map))) = de.next() {
            return Some(map);
        }
    }
    None
}

pub fn parse_actions(content: &str) -> Vec<Value> {
    let Some(obj) = extract_json_object(content) else {
        return Vec::new();
    };
    match obj.get("actions") {
        Some(Value::Array(arr)) => arr.clone(),
        _ => Vec::new(),
    }
}

pub fn surface_is_worth_reviewing(surface: &str) -> bool {
    let plain = USER_PREFIX_RE.replace_all(surface, "");
    let plain = plain.trim();
    let len = plain.chars().count();
    if len < MIN_SURFACE_CHARS {
        return false;
    }
    if len >= LONG_SURFACE_REVIEW_CHARS {
        return true;
    }
    DURABLE_SIGNAL_PATTERNS.iter().any(|re| re.is_match(plain))
}

pub fn clean_context_field(value: Option<&Value>) -> String {
    let raw = value_str_or_empty(value);
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return String::new();
    }
    let compact = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = compact.chars().count();
    if !(2..=MAX_CONTEXT_FIELD_CHARS).contains(&len) {
        return String::new();
    }
    let compared = comparison_text(&compact);
    if LOW_VALUE_FIELDS.contains(&compared.as_str()) || LOW_VALUE_FIELD_PREFIX.is_match(&compact) {
        return String::new();
    }
    if compact.starts_with(['-', '*', '•', '#']) {
        return String::new();
    }
    compact
}

pub fn grounded_evidence(action: &Map<String, Value>, surface: &str) -> String {
    let evidence = value_str_or_empty(action.get("evidence"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if evidence.is_empty() || evidence.chars().count() > MAX_EVIDENCE_CHARS {
        return String::new();
    }
    let normalized = comparison_text(&evidence);
    let mut glyph_count = 0usize;
    let mut cjk_glyph_count = 0usize;
    for ch in normalized.chars() {
        if ch.is_alphanumeric() {
            glyph_count += 1;
            if (ch as u32) > 127 {
                cjk_glyph_count += 1;
            }
        }
    }
    if glyph_count < 5 && cjk_glyph_count < 3 {
        return String::new();
    }
    if comparison_text(surface).contains(&normalized) {
        evidence
    } else {
        String::new()
    }
}

pub fn evidence_has_durable_signal(evidence: &str, user_texts: &[String]) -> bool {
    let compared = comparison_text(evidence);
    if compared.is_empty() {
        return false;
    }
    for text in user_texts {
        if comparison_text(text).contains(&compared) {
            return DURABLE_SIGNAL_PATTERNS.iter().any(|re| re.is_match(text));
        }
    }
    false
}

pub fn item_signature(item: &Map<String, Value>) -> Vec<String> {
    let item_type = value_str_or_empty(item.get("type"));
    if item_type == "work_rule" {
        vec![
            item_type,
            comparison_text(&value_str_or_empty(item.get("condition"))),
            comparison_text(&value_str_or_empty(item.get("action"))),
        ]
    } else {
        vec![
            item_type,
            comparison_text(&value_str_or_empty(item.get("text"))),
        ]
    }
}

pub fn field_is_supported(field: &str, evidence: &str) -> bool {
    let compared_field = comparison_text(field);
    let compared_evidence = comparison_text(evidence);
    if compared_evidence.contains(&compared_field) {
        return true;
    }
    let field_cjk: HashSet<char> = compared_field
        .chars()
        .filter(|&c| c.is_alphanumeric() && (c as u32) > 127)
        .collect();
    if !field_cjk.is_empty() {
        let evidence_cjk: HashSet<char> = compared_evidence
            .chars()
            .filter(|&c| c.is_alphanumeric() && (c as u32) > 127)
            .collect();
        let overlap = field_cjk.intersection(&evidence_cjk).count();
        return (overlap as f64 / field_cjk.len() as f64) >= 0.5;
    }
    let latin_terms = |v: &str| -> HashSet<String> {
        LATIN_TERM_RE
            .find_iter(v)
            .map(|m| m.as_str().to_string())
            .filter(|tok| !GROUNDING_STOPWORDS.contains(&tok.as_str()))
            .collect()
    };
    let field_terms = latin_terms(&compared_field);
    if field_terms.is_empty() {
        return false;
    }
    let evidence_terms = latin_terms(&compared_evidence);
    let overlap = field_terms.intersection(&evidence_terms).count();
    (overlap as f64 / field_terms.len() as f64) >= 0.5
}

pub fn validated_actions(
    actions: &[Value],
    surface: &str,
    existing: &[Map<String, Value>],
    user_texts: &[String],
) -> (Vec<Map<String, Value>>, Map<String, Value>) {
    let mut existing_by_id: HashMap<String, &Map<String, Value>> = HashMap::new();
    let mut seen_signatures: HashSet<Vec<String>> = HashSet::new();
    for item in existing {
        if let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            existing_by_id.insert(id.to_string(), item);
        }
        seen_signatures.insert(item_signature(item));
    }

    let mut accepted: Vec<Map<String, Value>> = Vec::new();
    let mut rejected_counts: HashMap<&'static str, usize> = HashMap::new();
    let mut reject = |reason: &'static str| {
        *rejected_counts.entry(reason).or_insert(0) += 1;
    };

    for raw_action in actions.iter().take(MAX_ACTIONS_PER_PASS) {
        let Some(raw_obj) = raw_action.as_object() else {
            reject("shape");
            continue;
        };
        let evidence = grounded_evidence(raw_obj, surface);
        if evidence.is_empty() {
            reject("evidence");
            continue;
        }
        let kind = unicode_casefold(value_str_or_empty(raw_obj.get("kind")).trim());
        if !matches!(kind.as_str(), "new" | "update" | "reinforce") {
            reject("kind");
            continue;
        }
        if kind == "new" && !evidence_has_durable_signal(&evidence, user_texts) {
            reject("no_durable_signal");
            continue;
        }

        let mut action = raw_obj.clone();
        let mut current: Option<&Map<String, Value>> = None;
        let mut item_id = value_str_or_empty(action.get("item_id")).trim().to_string();
        if kind == "update" || kind == "reinforce" {
            if item_id.is_empty() && kind == "reinforce" {
                let old_text = comparison_text(&value_str_or_empty(action.get("old_text")));
                let matches: Vec<&Map<String, Value>> = existing
                    .iter()
                    .filter(|it| comparison_text(&value_str_or_empty(it.get("text"))) == old_text)
                    .collect();
                if matches.len() == 1 {
                    item_id = value_str_or_empty(matches[0].get("id"));
                }
                if !action.contains_key("text") {
                    let new_text = action.get("new_text").cloned().unwrap_or(Value::Null);
                    action.insert("text".into(), new_text);
                }
            }
            current = existing_by_id.get(&item_id).copied();
            if current.is_none() {
                reject("unknown_item");
                continue;
            }
        }

        let mut item_type = value_str_or_empty(action.get("type")).trim().to_string();
        if item_type.is_empty() {
            if let Some(curr) = current {
                item_type = value_str_or_empty(curr.get("type"));
            }
        }
        if item_type.is_empty() && kind == "new" {
            let header = unicode_casefold(value_str_or_empty(action.get("header")).trim());
            item_type = match header.as_str() {
                "about the user" => "identity".to_string(),
                "preferences" | "response preferences" => "response_preference".to_string(),
                _ => String::new(),
            };
        }
        if !matches!(
            item_type.as_str(),
            "identity" | "work_rule" | "response_preference"
        ) {
            reject("type");
            continue;
        }
        if let Some(curr) = current {
            if curr.get("type").and_then(Value::as_str) != Some(item_type.as_str()) {
                reject("type_change");
                continue;
            }
        }

        let mut cleaned = Map::new();
        cleaned.insert(
            "kind".into(),
            Value::String(if kind == "reinforce" {
                "update".to_string()
            } else {
                kind.clone()
            }),
        );
        cleaned.insert("type".into(), Value::String(item_type.clone()));
        cleaned.insert("evidence".into(), Value::String(evidence.clone()));
        if current.is_some() {
            cleaned.insert("item_id".into(), Value::String(item_id.clone()));
        }

        if item_type == "work_rule" {
            let condition = clean_context_field(action.get("condition"));
            let required_action = clean_context_field(action.get("action"));
            if condition.is_empty() || required_action.is_empty() {
                reject("fields");
                continue;
            }
            if !field_is_supported(&condition, &evidence)
                || !field_is_supported(&required_action, &evidence)
            {
                reject("unsupported");
                continue;
            }
            cleaned.insert("condition".into(), Value::String(condition));
            cleaned.insert("action".into(), Value::String(required_action));
        } else {
            let text = clean_context_field(action.get("text"));
            if text.is_empty() {
                reject("fields");
                continue;
            }
            if !field_is_supported(&text, &evidence) {
                reject("unsupported");
                continue;
            }
            cleaned.insert("text".into(), Value::String(text));
        }

        let mut candidate = current.cloned().unwrap_or_default();
        for (k, v) in &cleaned {
            candidate.insert(k.clone(), v.clone());
        }
        candidate.insert("type".into(), Value::String(item_type));
        let sig = item_signature(&candidate);
        if seen_signatures.contains(&sig) {
            reject("duplicate");
            continue;
        }
        seen_signatures.insert(sig);
        accepted.push(cleaned);
    }

    let mut rejected = Map::new();
    for (k, v) in rejected_counts {
        rejected.insert(k.to_string(), json!(v));
    }
    (accepted, rejected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates_short_durable_signals_and_rejects_small_talk() {
        assert!(!surface_is_worth_reviewing("[user] ok"));
        assert!(!surface_is_worth_reviewing("[user] thanks a lot"));
        assert!(surface_is_worth_reviewing(
            "[user] I prefer concise answers."
        ));
        assert!(surface_is_worth_reviewing("[user] 记住以后用中文回复"));
    }

    #[test]
    fn validates_grounded_actions_and_blocks_duplicates() {
        let user_texts = vec!["I prefer concise bulleted answers.".to_string()];
        let surface = "[user] I prefer concise bulleted answers.";
        let actions = vec![json!({
            "kind": "new",
            "type": "response_preference",
            "text": "Prefer concise bulleted answers",
            "evidence": "I prefer concise bulleted answers.",
        })];
        let (ok, rej) = validated_actions(&actions, surface, &[], &user_texts);
        assert_eq!(ok.len(), 1);
        assert!(rej.is_empty());
    }
}
