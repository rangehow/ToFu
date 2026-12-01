//! Memory-facing relevance helpers and search match formatting.
//!
//! The document text assembles exactly the parts of `_memory_document_text`:
//! name, description, trigger, every tag (when the value is a list), then the
//! body prefix for body-inclusive corpora.

use serde_json::{Map, Value};

use crate::contracts::{lesson_trust_class, MEMORY_SEARCH_BODY_MAX_CHARS};
use crate::redact::redact_secret_shapes;

/// The string fields `_build_memory_doc` reads from a memory dict.
pub struct MemoryFields {
    pub name: String,
    pub description: String,
    pub trigger: String,
    pub tags: Vec<String>,
    pub body: Option<String>,
}

impl MemoryFields {
    pub fn document_text(&self, include_body: bool, body_max_chars: usize) -> String {
        let mut parts: Vec<&str> = vec![&self.name, &self.description, &self.trigger];
        for tag in &self.tags {
            parts.push(tag);
        }
        let body_prefix;
        if include_body {
            if let Some(body) = &self.body {
                if !body.is_empty() {
                    // Python `body[:MEMORY_SEARCH_BODY_MAX_CHARS]` counts
                    // code points, not UTF-8 bytes.
                    body_prefix = body.chars().take(body_max_chars).collect::<String>();
                    parts.push(&body_prefix);
                }
            }
        }
        parts.join(" ")
    }

    pub fn from_json(memory: &Map<String, Value>, include_body: bool) -> Result<Self, String> {
        let text_field = |key: &str| -> Result<String, String> {
            match memory.get(key) {
                None => Ok(String::new()),
                Some(Value::String(s)) => Ok(s.clone()),
                Some(_) => Err(format!("memory field '{key}' must be a string")),
            }
        };
        let name = text_field("name")?;
        let description = text_field("description")?;
        let trigger = text_field("trigger")?;
        let tags = match memory.get("tags") {
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err("memory tag must be a string".into());
                    };
                    out.push(s.to_string());
                }
                out
            }
            _ => Vec::new(),
        };
        let body = if !include_body {
            None
        } else {
            match memory.get("body") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => None,
                Some(Value::String(s)) if s.is_empty() => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err("memory field 'body' must be a string".into()),
            }
        };
        Ok(Self {
            name,
            description,
            trigger,
            tags,
            body,
        })
    }
}

pub fn memory_document_text_json(
    memory: &Map<String, Value>,
    include_body: bool,
    body_max_chars: Option<usize>,
) -> Result<String, String> {
    let fields = MemoryFields::from_json(memory, include_body)?;
    Ok(fields.document_text(
        include_body,
        body_max_chars.unwrap_or(MEMORY_SEARCH_BODY_MAX_CHARS),
    ))
}

/// Format ranked active lessons (score > 0, best first) for the `search_memories` tool.
pub fn format_memory_matches(relevant: &[Map<String, Value>], top_k: usize) -> String {
    let shown_count = relevant.len().min(top_k);
    let results = &relevant[..shown_count];
    let mut parts = vec![
        format!(
            "Found {} matching memories (showing top {shown_count}):",
            relevant.len()
        ),
        String::new(),
    ];
    for (idx, mem) in results.iter().enumerate() {
        let rank = idx + 1;
        let tags: Vec<&str> = mem
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!("  tags: {}", tags.join(", "))
        };
        let repeats = mem
            .get("recurrences")
            .and_then(Value::as_object)
            .map(Map::len)
            .unwrap_or(0);
        let repeat_str = if repeats > 0 {
            format!("; repeated {repeats}x")
        } else {
            String::new()
        };
        let name = mem.get("name").and_then(Value::as_str).unwrap_or("");
        let id = mem.get("id").and_then(Value::as_str).unwrap_or("");
        let scope = mem.get("scope").and_then(Value::as_str).unwrap_or("");
        let desc = mem.get("description").and_then(Value::as_str).unwrap_or("");
        let fp = mem.get("filepath").and_then(Value::as_str).unwrap_or("");
        let trust = lesson_trust_class(mem);
        parts.push(format!(
            "{rank}. **{name}** (id: {id}; scope: {scope}; trust: {trust}{repeat_str})\n   {desc}\n   path: {fp}{tag_str}"
        ));
    }
    let remaining = relevant.len() - shown_count;
    if remaining > 0 {
        parts.push(format!(
            "\n{remaining} more matches not shown. Refine your query for more specific results."
        ));
    }
    parts.push(
        "\nOpen one with search_memories(memory_id=\"<id>\"): its full text, trust and \
         provenance. Inferred means an agent report or unrecorded source: check it \
         before relying on it."
            .to_string(),
    );
    redact_secret_shapes(&parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(body: Option<&str>) -> MemoryFields {
        MemoryFields {
            name: "parser".to_string(),
            description: "rollback".to_string(),
            trigger: "state".to_string(),
            tags: vec!["a".to_string(), "b".to_string()],
            body: body.map(str::to_string),
        }
    }

    #[test]
    fn metadata_only_matches_the_join_shape() {
        assert_eq!(
            fields(None).document_text(false, 2_000),
            "parser rollback state a b"
        );
    }

    #[test]
    fn body_prefix_counts_characters() {
        assert_eq!(
            fields(Some("中文海报")).document_text(true, 2),
            "parser rollback state a b 中文"
        );
        assert_eq!(
            fields(Some("")).document_text(true, 2),
            "parser rollback state a b"
        );
    }
}
