//! Search-only extraction from already admitted source documents.
//! Preserves public text fields and source roles; never stringifies tool/image
//! objects. Chunks overlap by the maximum query width from the shared contract.

use crate::generated_conversation_search::{CHUNK_CHARACTERS, CHUNK_OVERLAP_CHARACTERS};
use crate::turn_search_projection::TurnSearchDocument;
use serde_json::{Map, Value};
use std::borrow::Cow;

fn field_text(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => Cow::Borrowed(text),
        Value::Array(parts) => Cow::Owned(
            parts
                .iter()
                .filter_map(|part| {
                    (part.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| part.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect(),
        ),
        _ => Cow::Borrowed(""),
    }
}

pub(crate) fn chunks(
    turn_id: &str,
    ordinal: u64,
    actor: &str,
    projection: &Map<String, Value>,
    output: &mut Vec<TurnSearchDocument>,
) {
    let role = projection
        .get("role")
        .and_then(Value::as_str)
        .filter(|role| matches!(*role, "user" | "assistant"))
        .unwrap_or(
            if matches!(actor, "human" | "critic" | "virtual_user" | "user") {
                "user"
            } else {
                "assistant"
            },
        );
    collect_chunks(turn_id, ordinal, role, projection, output);
}

/// Settled Turn roles follow the authoritative actor, as the sidecar's
/// turn_snapshot/legacy-message projection does; archive messages keep role.
pub(crate) fn chunks_for_turn(
    turn_id: &str,
    ordinal: u64,
    actor: &str,
    projection: &Map<String, Value>,
    output: &mut Vec<TurnSearchDocument>,
) {
    let role = if matches!(actor, "human" | "critic" | "virtual_user" | "user") {
        "user"
    } else {
        "assistant"
    };
    collect_chunks(turn_id, ordinal, role, projection, output);
}

fn collect_chunks(
    turn_id: &str,
    ordinal: u64,
    role: &str,
    projection: &Map<String, Value>,
    output: &mut Vec<TurnSearchDocument>,
) {
    let mut chunk_index = 0;
    for field in [
        "originalContent",
        "content",
        "translatedContent",
        "thinking",
    ] {
        let Some(value) = projection.get(field) else {
            continue;
        };
        let text = field_text(value);
        // One decoding pass collects the byte offset of every candidate
        // chunk start (each STEP characters) and every full chunk end
        // (CHUNK characters after its start). The previous implementation
        // re-scanned from each chunk head to find the next start, decoding
        // CHUNK + STEP characters per STEP of progress (2.14x at the
        // generated 4096/512 constants). A candidate start is real only
        // when the previous chunk was full, matching the original break
        // on a short final chunk.
        let step = CHUNK_CHARACTERS - CHUNK_OVERLAP_CHARACTERS;
        let mut starts: Vec<usize> = Vec::new();
        let mut ends: Vec<usize> = Vec::new();
        // Countdowns to the next start (every STEP chars) and next full
        // chunk end (first at char CHUNK, then every STEP chars).
        let mut until_start = 0usize;
        let mut until_end = CHUNK_CHARACTERS;
        for (byte, _) in text.char_indices() {
            if until_start == 0 {
                starts.push(byte);
            }
            until_start += 1;
            if until_start == step {
                until_start = 0;
            }
            if until_end == 0 {
                ends.push(byte);
                until_end = step;
            }
            until_end -= 1;
        }
        for (slot, start) in starts.iter().enumerate() {
            if slot > ends.len() {
                break;
            }
            let end = ends.get(slot).copied().unwrap_or(text.len());
            output.push(TurnSearchDocument {
                turn_id: turn_id.to_owned(),
                ordinal,
                chunk_index,
                role: role.to_owned(),
                match_field: field.to_owned(),
                search_text: text[*start..end].to_owned(),
            });
            chunk_index += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chunks_preserve_tail_overlap_roles_and_only_public_text_parts() {
        let value = json!({"role":"user", "originalContent":format!("{}tail", "界".repeat(12_000)),
            "content":[{"type":"image","text":"private-image"}, {"type":"text","text":"typed"}, "not-a-part"],
            "thinking":"reason", "translatedContent":"translation"});
        let mut documents = Vec::new();
        chunks(
            "turn",
            4,
            "assistant",
            value.as_object().unwrap(),
            &mut documents,
        );
        assert!(documents
            .iter()
            .all(|d| d.role == "user" && d.search_text.chars().count() <= CHUNK_CHARACTERS));
        assert!(documents.iter().any(|d| d.search_text.ends_with("tail")));
        assert_eq!(
            documents[0]
                .search_text
                .chars()
                .rev()
                .take(CHUNK_OVERLAP_CHARACTERS)
                .collect::<String>(),
            documents[1]
                .search_text
                .chars()
                .take(CHUNK_OVERLAP_CHARACTERS)
                .collect::<String>()
        );
        let content = documents
            .iter()
            .find(|d| d.match_field == "content")
            .unwrap();
        assert_eq!(content.search_text, "typed");
        assert_eq!(documents.last().unwrap().match_field, "thinking");
    }
}
