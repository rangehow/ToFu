//! Owner-scoped bounded transcript reads for the canonical conversation reference renderer.

use super::{get_document, parse_message_page};
use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use tofu_business_domains::conv_ref::{self, ConvRefState};

// The public reference export uses the same head and tail as conversation references.
const HEAD: i64 = 3;
const TAIL: i64 = 60;

fn read_error(code: &str, message: &str) -> RouteStorageError {
    RouteStorageError::new(
        code,
        message,
        false,
        None,
        Some("conversation.get".to_owned()),
    )
}

fn pages_changed() -> RouteStorageError {
    read_error(
        "database_conflict",
        "conversation transcript changed during a windowed read",
    )
}

fn take_messages(document: &mut Map<String, Value>) -> Result<Vec<Value>, RouteStorageError> {
    match document.remove("messages") {
        Some(Value::Array(messages)) => Ok(messages),
        _ => Err(read_error(
            "database_protocol_error",
            "conversation transcript projection is malformed",
        )),
    }
}

pub(super) async fn render(
    routes: &NativeRoutes,
    owner: i64,
    conversation_id: &str,
    include_details: bool,
) -> Result<Option<Value>, RouteStorageError> {
    let Some(mut tail_doc) = get_document(routes, conversation_id, owner, TAIL, None).await? else {
        return Ok(None);
    };
    let tail = take_messages(&mut tail_doc)?;
    let (tail_start, total) = parse_message_page(&tail_doc, tail.len() as i64, None)?;
    if tail_start != (total - TAIL).max(0) {
        return Err(pages_changed());
    }
    let metadata = tail_doc
        .get("metadata")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            read_error(
                "database_protocol_error",
                "conversation metadata projection is malformed",
            )
        })?;

    let mut kept = Vec::new();
    let head_count = HEAD.min(tail_start);
    if head_count > 0 {
        let Some(mut head_doc) =
            get_document(routes, conversation_id, owner, head_count, Some(head_count)).await?
        else {
            return Err(pages_changed());
        };
        let head = take_messages(&mut head_doc)?;
        let (start, head_total) =
            parse_message_page(&head_doc, head.len() as i64, Some(head_count))?;
        let revision = metadata.get("rev").and_then(Value::as_u64);
        let head_revision = head_doc
            .get("metadata")
            .and_then(|value| value.get("rev"))
            .and_then(Value::as_u64);
        if start != 0 || head_total != total || revision.is_none() || revision != head_revision {
            return Err(pages_changed());
        }
        kept.extend(head.into_iter().enumerate());
    }
    kept.extend((tail_start as usize..).zip(tail));
    conv_ref::dispatch(
        &mut ConvRefState,
        "convref_render_prose",
        &json!({
            "title": metadata.get("title"),
            "conversation_id": conversation_id,
            "settings": metadata.get("settings"),
            "kept": kept,
            "total": total,
            "omitted": tail_start - head_count,
            "include_tool_details": include_details,
            "transcript_head": HEAD,
        }),
    )
    .map(Some)
    .map_err(|_| {
        read_error(
            "database_protocol_error",
            "conversation reference rendering failed",
        )
    })
}
