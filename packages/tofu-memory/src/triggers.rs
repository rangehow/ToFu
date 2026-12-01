//! Lesson trigger backfill prompt, parser, and surgical frontmatter insertion.
//!
//! Pure-Rust owner replacing `lib/memory/triggers.py` logic.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::contracts::{normalize_memory_trigger, ContractError, MEMORY_TRIGGER_MAX_CHARS};

static FRONTMATTER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\A---\n(.*?)\n---").expect("valid FRONTMATTER_RE"));

pub fn trigger_backfill_system() -> String {
    format!(
        "You write the TRIGGER of one lesson from an AI coding agent's memory.\n\n\
The trigger describes the situation in which an agent needs this lesson, the way that situation\n\
looks BEFORE the agent knows the lesson. Memory is searched by keywords from the task request the\n\
agent receives, so the trigger must use the words such a request, or the work leading up to the\n\
problem, would contain:\n\
- the kind of work that leads into it (what someone asks for, e.g. \"change the studio page UI and\n\
  check it in a browser\", \"certify the storage engine\", \"submit a training job to Hope\");\n\
- the specific components, files, paths, commands, tools or services involved;\n\
- the symptoms or exact error text an agent would observe.\n\n\
Do not state the cause, the fix or the rule: those are already in the lesson. Name concrete things;\n\
leave out generic words that fit any lesson (agent, task, issue, problem, fix, bug). Write in the\n\
language(s) the lesson itself uses, keeping identifiers verbatim.\n\n\
One line, at most {MEMORY_TRIGGER_MAX_CHARS} characters. Reply with one JSON object only:\n\
{{\"trigger\": \"<the trigger>\"}}"
    )
}

pub fn trigger_backfill_input(lesson_markdown: &str) -> String {
    format!("LESSON:\n{lesson_markdown}")
}

#[derive(Debug, Clone)]
pub enum TriggerParseError {
    Value(String),
    Contract(ContractError),
}

pub fn parse_trigger(text: &str) -> Result<String, TriggerParseError> {
    let Some(start) = text.find('{') else {
        return Err(TriggerParseError::Value("no JSON object".into()));
    };
    let Some(end) = text.rfind('}') else {
        return Err(TriggerParseError::Value("no JSON object".into()));
    };
    if end <= start {
        return Err(TriggerParseError::Value("no JSON object".into()));
    }
    let slice = &text[start..=end];
    let parsed: Value = serde_json::from_str(slice)
        .map_err(|e| TriggerParseError::Value(format!("invalid JSON: {e}")))?;
    let Some(obj) = parsed.as_object() else {
        return Err(TriggerParseError::Value("trigger must be a string".into()));
    };
    let Some(raw) = obj.get("trigger").and_then(Value::as_str) else {
        return Err(TriggerParseError::Value("trigger must be a string".into()));
    };
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trigger =
        normalize_memory_trigger(&Value::String(collapsed)).map_err(TriggerParseError::Contract)?;
    if trigger.is_empty() {
        return Err(TriggerParseError::Value("empty trigger".into()));
    }
    Ok(trigger)
}

pub fn has_trigger_line(lesson_markdown: &str) -> bool {
    let Some(cap) = FRONTMATTER_RE.captures(lesson_markdown) else {
        return false;
    };
    let Some(group) = cap.get(1) else {
        return false;
    };
    group
        .as_str()
        .lines()
        .any(|line| line.starts_with("trigger:"))
}

pub fn with_trigger_line(lesson_markdown: &str, trigger: &str) -> Result<String, ContractError> {
    let Some(cap) = FRONTMATTER_RE.captures(lesson_markdown) else {
        return Ok(lesson_markdown.to_string());
    };
    if has_trigger_line(lesson_markdown) {
        return Ok(lesson_markdown.to_string());
    }
    let group = cap.get(1).expect("group 1");
    let normalized = normalize_memory_trigger(&Value::String(trigger.to_string()))?;
    let mut out = String::with_capacity(lesson_markdown.len() + normalized.len() + 10);
    out.push_str(&lesson_markdown[..group.end()]);
    out.push_str("\ntrigger: ");
    out.push_str(&normalized);
    out.push_str(&lesson_markdown[group.end()..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_inserts_trigger_line() {
        let parsed = parse_trigger("Sure:\n{\"trigger\": \"run   pytest  on storage\"}").unwrap();
        assert_eq!(parsed, "run pytest on storage");

        let md = "---\nname: Demo\n---\n\nbody\n";
        assert!(!has_trigger_line(md));
        let updated = with_trigger_line(md, &parsed).unwrap();
        assert_eq!(
            updated,
            "---\nname: Demo\ntrigger: run pytest on storage\n---\n\nbody\n"
        );
        assert!(has_trigger_line(&updated));
        assert_eq!(with_trigger_line(&updated, "other").unwrap(), updated);
    }
}
