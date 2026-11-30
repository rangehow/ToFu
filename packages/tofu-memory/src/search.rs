//! Memory-facing relevance helpers shared by the Python bindings.
//!
//! The document text assembles exactly the parts of
//! `_memory_document_text`: name, description, trigger, every tag (when the
//! value is a list), then the body prefix for body-inclusive corpora. Joining
//! and truncation happen here so the ranking input never drifts from the
//! Python owner.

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
        assert_eq!(fields(None).document_text(false, 2_000), "parser rollback state a b");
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
