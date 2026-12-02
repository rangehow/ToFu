//! Pure-Rust Feishu message chunking and delivery planning.

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::feishu::{opt_i64, opt_str};

const DEFAULT_MSG_LIMIT: usize = 4000;

/// Split text into chunks fitting Feishu's Unicode character limit.
///
/// Mirrors Python's `split_message`: prefers newline boundaries, then spaces,
/// then hard cuts, stripping leading newlines from the remaining tail.
pub(crate) fn split_text_chunks(text: &str, limit: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return vec![text.to_owned()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut start: usize = 0;
    while start < chars.len() {
        let remaining = chars.len() - start;
        if remaining <= limit {
            chunks.push(chars[start..].iter().collect());
            break;
        }
        let window = &chars[start..start + limit];
        let mut cut = window
            .iter()
            .rposition(|&c| c == '\n')
            .filter(|&pos| pos > 0)
            .unwrap_or(0);
        if cut == 0 {
            cut = window
                .iter()
                .rposition(|&c| c == ' ')
                .filter(|&pos| pos > 0)
                .unwrap_or(0);
        }
        if cut == 0 {
            cut = limit;
        }
        chunks.push(chars[start..start + cut].iter().collect());
        start += cut;
        while start < chars.len() && chars[start] == '\n' {
            start += 1;
        }
    }
    chunks
}

/// Split a Feishu message string into chunks within `limit` Unicode chars.
pub(crate) fn op_split_message(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or_default();
    let limit_raw = opt_i64(payload, "limit").unwrap_or(DEFAULT_MSG_LIMIT as i64);
    if limit_raw <= 0 {
        return Err(CoreUtilsError::value_error("limit must be positive"));
    }
    let chunks = split_text_chunks(text, limit_raw as usize);
    Ok(json!({ "chunks": chunks }))
}

/// Plan chunked Feishu delivery actions (`reply` > `chat_id` > `open_id`) with JSON content bodies.
pub(crate) fn op_plan_send_text(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or_default();
    if text.is_empty() {
        return Ok(json!({
            "skip": true,
            "no_target": false,
            "actions": [],
        }));
    }
    let message_id = opt_str(payload, "message_id").filter(|s| !s.is_empty());
    let chat_id = opt_str(payload, "chat_id").filter(|s| !s.is_empty());
    let open_id = opt_str(payload, "open_id").filter(|s| !s.is_empty());
    let limit_raw = opt_i64(payload, "limit").unwrap_or(DEFAULT_MSG_LIMIT as i64);
    if limit_raw <= 0 {
        return Err(CoreUtilsError::value_error("limit must be positive"));
    }

    let chunks = split_text_chunks(text, limit_raw as usize);
    let mut actions: Vec<Value> = Vec::with_capacity(chunks.len());
    let mut no_target = false;

    for (idx, chunk) in chunks.iter().enumerate() {
        let content = serde_json::to_string(&json!({ "text": chunk }))
            .map_err(|e| CoreUtilsError::value_error(format!("failed to encode chunk: {e}")))?;
        if let (0, Some(mid)) = (idx, message_id) {
            actions.push(json!({
                "kind": "reply",
                "target": mid,
                "msg_type": "text",
                "content": content,
            }));
            continue;
        }
        if let Some(cid) = chat_id {
            actions.push(json!({
                "kind": "chat_id",
                "target": cid,
                "msg_type": "text",
                "content": content,
            }));
        } else if let Some(oid) = open_id {
            actions.push(json!({
                "kind": "open_id",
                "target": oid,
                "msg_type": "text",
                "content": content,
            }));
        } else {
            no_target = true;
            break;
        }
    }

    Ok(json!({
        "skip": false,
        "no_target": no_target,
        "total_chunks": chunks.len(),
        "actions": actions,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_prefers_newline_then_space_then_hard_cut() {
        assert_eq!(split_text_chunks("short", 10), vec!["short"]);
        assert_eq!(
            split_text_chunks("abc\ndef\nghi", 6),
            vec!["abc", "def", "ghi"]
        );
        assert_eq!(
            split_text_chunks("hello world!", 8),
            vec!["hello", " world!"]
        );
        assert_eq!(
            split_text_chunks("abcdefghij", 4),
            vec!["abcd", "efgh", "ij"]
        );
        // Unicode code-point counting (Chinese characters)
        assert_eq!(
            split_text_chunks("一二三四五六", 4),
            vec!["一二三四", "五六"]
        );
    }

    #[test]
    fn plan_send_text_replies_first_chunk_then_uses_chat_id() {
        let plan = op_plan_send_text(&json!({
            "message_id": "m1",
            "chat_id": "oc_1",
            "open_id": "ou_1",
            "text": "aaaa\nbbbb",
            "limit": 5
        }))
        .unwrap();
        let actions = plan["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["kind"], json!("reply"));
        assert_eq!(actions[0]["target"], json!("m1"));
        assert_eq!(actions[1]["kind"], json!("chat_id"));
        assert_eq!(actions[1]["target"], json!("oc_1"));
    }

    #[test]
    fn plan_send_text_reports_no_target_and_skip() {
        let skipped = op_plan_send_text(&json!({ "text": "" })).unwrap();
        assert_eq!(skipped["skip"], json!(true));

        let no_target = op_plan_send_text(&json!({ "text": "hello" })).unwrap();
        assert_eq!(no_target["no_target"], json!(true));
        assert!(no_target["actions"].as_array().unwrap().is_empty());
    }
}
