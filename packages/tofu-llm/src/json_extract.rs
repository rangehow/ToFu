//! Shared LLM-output JSON extraction, fence stripping, balanced-block scanning,
//! and best-effort truncation repair (`lib/llm/llm_json.py`, `lib/llm/json_extract.py`).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

pub fn strip_code_fences(text: &str) -> String {
    let mut s = text.trim();
    if s.starts_with("```") {
        s = match s.split_once('\n') {
            Some((_, rest)) => rest,
            None => &s[3..],
        };
        if let Some(stripped) = s.strip_suffix("```") {
            s = stripped;
        }
    }
    s.trim().to_owned()
}

pub fn first_balanced_block(s: &str) -> Option<Value> {
    for (opener, closer) in [('{', '}'), ('[', ']')] {
        let Some(start) = s.find(opener) else {
            continue;
        };
        let mut depth: i32 = 0;
        let mut in_string = false;
        let mut escape_next = false;
        for (offset, ch) in s[start..].char_indices() {
            if escape_next {
                escape_next = false;
                continue;
            }
            if ch == '\\' && in_string {
                escape_next = true;
                continue;
            }
            if ch == '"' {
                in_string = !in_string;
                continue;
            }
            if in_string {
                continue;
            }
            if ch == opener {
                depth += 1;
            } else if ch == closer {
                depth -= 1;
                if depth == 0 {
                    let end = start + offset + ch.len_utf8();
                    if let Ok(val) = serde_json::from_str::<Value>(&s[start..end]) {
                        return Some(val);
                    }
                    break;
                }
            }
        }
    }
    None
}

pub fn repair_truncated_json(s: &str) -> Option<Value> {
    let start = match (s.find('{'), s.find('[')) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };

    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escape_next = false;
    let mut last_safe: Option<usize> = None;

    for (offset, ch) in s[start..].char_indices() {
        let i = start + offset;
        let next_i = i + ch.len_utf8();
        if escape_next {
            escape_next = false;
            continue;
        }
        if in_string {
            if ch == '\\' {
                escape_next = true;
            } else if ch == '"' {
                in_string = false;
                last_safe = Some(next_i);
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
        } else if ch == '{' || ch == '[' {
            stack.push(if ch == '{' { '}' } else { ']' });
        } else if ch == '}' || ch == ']' {
            stack.pop();
            last_safe = Some(next_i);
        } else if matches!(
            ch,
            '0'..='9' | 't' | 'r' | 'u' | 'e' | 'f' | 'a' | 'l' | 's' | 'n' | '.' | '-' | '+' | 'E'
        ) {
            last_safe = Some(next_i);
        } else if matches!(ch, ' ' | '\t' | '\r' | '\n' | ',' | ':')
            && matches!(ch, ' ' | '\t' | '\r' | '\n')
        {
            last_safe = Some(last_safe.map_or(i, |prev| prev.max(i)));
        }
    }

    let end = last_safe?;
    if end <= start {
        return None;
    }

    let fragment = s[start..end].trim_end().trim_end_matches(',');
    let mut candidate = String::with_capacity(fragment.len() + stack.len());
    candidate.push_str(fragment);
    for ch in stack.into_iter().rev() {
        candidate.push(ch);
    }
    serde_json::from_str::<Value>(&candidate).ok()
}

pub fn extract_json(text: &str, repair: bool) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    let s = strip_code_fences(text);
    if let Ok(val) = serde_json::from_str::<Value>(&s) {
        return Some(val);
    }
    if let Some(block) = first_balanced_block(&s) {
        return Some(block);
    }
    if repair {
        return repair_truncated_json(&s);
    }
    None
}

fn fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```(?:json)?\s*(\{.*\})\s*```").unwrap())
}

pub fn extract_first_json_object(content: &str) -> Result<Option<Value>, String> {
    if content.is_empty() {
        return Ok(None);
    }
    let trimmed = content.trim();
    let candidate = if let Some(caps) = fence_re().captures(trimmed) {
        caps.get(1).map(|m| m.as_str()).unwrap_or(trimmed)
    } else if let Some(brace) = trimmed.find('{') {
        if brace > 0 {
            &trimmed[brace..]
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    match serde_json::from_str::<Value>(candidate) {
        Ok(val) => Ok(Some(val)),
        Err(err) => Err(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_strip_and_extract() {
        assert_eq!(strip_code_fences("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(
            extract_json("Here is result:\n```json\n{\"k\":\"v\"}\n```", false),
            Some(json!({"k": "v"}))
        );
        assert_eq!(
            extract_json("{\"a\": [1, 2, 3", true),
            Some(json!({"a": [1, 2, 3]}))
        );
    }
}
