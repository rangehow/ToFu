//! Read and render a revision-consistent bounded conversation reference.
//! The caller supplies an owner-bound storage read for one conversation.

use serde_json::{json, Map, Value};

use super::{dispatch, ConvRefState};

const HEAD: i64 = 3;
const TAIL: i64 = 60;

#[derive(Debug)]
pub enum ReadError<E> {
    Storage(E),
    Malformed,
    Changed,
}

pub struct ConversationReference {
    pub title: String,
    pub text: String,
}

pub fn read_reference<E>(
    conversation_id: &str,
    include_details: bool,
    mut read: impl FnMut(i64, Option<i64>) -> Result<Value, E>,
) -> Result<Option<ConversationReference>, ReadError<E>> {
    let tail = read(TAIL, None).map_err(ReadError::Storage)?;
    if tail.is_null() {
        return Ok(None);
    }
    let (mut tail, start, total) = take_page(tail, None)?;
    if start != (total - TAIL).max(0) {
        return Err(ReadError::Changed);
    }
    let tail_messages = take_messages(&mut tail)?;
    let metadata = tail
        .get("metadata")
        .and_then(Value::as_object)
        .ok_or(ReadError::Malformed)?;
    let head_count = HEAD.min(start);
    let mut kept = Vec::new();
    if head_count > 0 {
        let head = read(head_count, Some(head_count)).map_err(ReadError::Storage)?;
        if head.is_null() {
            return Err(ReadError::Changed);
        }
        let (mut head, head_start, head_total) = take_page(head, Some(head_count))?;
        let revision = metadata.get("rev").and_then(Value::as_u64);
        let head_revision = head
            .get("metadata")
            .and_then(|metadata| metadata.get("rev"))
            .and_then(Value::as_u64);
        if head_start != 0 || head_total != total || revision.is_none() || revision != head_revision
        {
            return Err(ReadError::Changed);
        }
        kept.extend(take_messages(&mut head)?.into_iter().enumerate());
    }
    kept.extend((start as usize..).zip(tail_messages));
    let title = metadata
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .unwrap_or("(untitled)");
    let text = dispatch(
        &mut ConvRefState,
        "convref_render_prose",
        &json!({
            "title":title,"conversation_id":conversation_id,"settings":metadata.get("settings"),
            "kept":kept,"total":total,"omitted":start - head_count,
            "include_tool_details":include_details,"transcript_head":HEAD,
        }),
    )
    .map_err(|_| ReadError::Malformed)?;
    let Value::String(text) = text else {
        return Err(ReadError::Malformed);
    };
    Ok(Some(ConversationReference {
        title: title.to_owned(),
        text,
    }))
}

fn take_messages<E>(document: &mut Map<String, Value>) -> Result<Vec<Value>, ReadError<E>> {
    match document.remove("messages") {
        Some(Value::Array(messages)) => Ok(messages),
        _ => Err(ReadError::Malformed),
    }
}

fn take_page<E>(
    value: Value,
    before: Option<i64>,
) -> Result<(Map<String, Value>, i64, i64), ReadError<E>> {
    let Value::Object(document) = value else {
        return Err(ReadError::Malformed);
    };
    let page = document
        .get("message_page")
        .and_then(Value::as_object)
        .ok_or(ReadError::Malformed)?;
    let field = |key: &str| {
        page.get(key)
            .and_then(Value::as_i64)
            .ok_or(ReadError::Malformed)
    };
    let (start, end, total) = (field("start")?, field("end")?, field("total_count")?);
    let len = document
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::len);
    if !(0 <= start && start <= end && end <= total && len == Some((end - start) as usize)) {
        return Err(ReadError::Malformed);
    }
    if end != before.unwrap_or(total) {
        return Err(ReadError::Changed);
    }
    Ok((document, start, total))
}
