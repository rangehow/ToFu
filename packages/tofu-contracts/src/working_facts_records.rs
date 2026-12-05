//! Working-fact record keys and the owner-only SQLite request boundary.
use serde_json::{json, Map, Value};

pub const FACTS: &str = "working_facts_v1";
pub const CONSUMERS: &str = "working_fact_consumers_v1";
pub const CONVERSATION: &str = "working_facts_conversation_id";

pub fn owns(payload: &Map<String, Value>) -> bool {
    matches!(
        payload.get("namespace").and_then(Value::as_str),
        Some(FACTS | CONSUMERS)
    ) || payload.contains_key(CONVERSATION)
}

pub fn key(
    owner: u64,
    tenant: Option<&str>,
    conversation: &str,
    digest: impl FnOnce(&[u8]) -> String,
) -> String {
    let bytes = serde_json::to_vec(&json!([owner, tenant, conversation]))
        .expect("working facts key components are serializable");
    digest(&bytes)
}

pub fn sqlite_scope<'a>(
    owner: u64,
    operation: &str,
    payload: &'a Map<String, Value>,
    digest: impl FnOnce(&[u8]) -> String,
) -> Option<(&'static str, &'a str)> {
    let conversation = payload.get(CONVERSATION)?.as_str()?;
    if owner == 0
        || payload.get("user_id")?.as_u64()? != owner
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        || conversation.is_empty()
        || conversation.chars().count() > 128
    {
        return None;
    }
    let key = key(owner, None, conversation, digest);
    let namespace = payload.get("namespace")?.as_str()?;
    let kind = match (namespace, operation) {
        (FACTS, "record.get") if payload.get("key")?.as_str()? == key => "query",
        (FACTS, "record.put") if payload.get("key")?.as_str()? == key => {
            let doc = payload.get("value")?.as_object()?;
            if doc.get("owner")?.as_u64()? != owner
                || doc.get("tenant").is_some_and(|value| !value.is_null())
                || doc.get("conversationId")?.as_str()? != conversation
                || payload.get("expected_version")?.as_u64().is_none()
            {
                return None;
            }
            "command"
        }
        (CONSUMERS, "record.list") => {
            let prefix = format!("{key}:");
            let valid_cursor = |field| {
                payload.get(field).is_none_or(|cursor| {
                    cursor.as_str().is_some_and(|cursor| {
                        cursor.is_empty()
                            || cursor.strip_prefix(&prefix).is_some_and(|suffix| {
                                suffix.len() == 64
                                    && suffix
                                        .bytes()
                                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                            })
                    })
                })
            };
            if payload.get("prefix")?.as_str()? != prefix
                || !valid_cursor("after_key")
                || !valid_cursor("before_key")
            {
                return None;
            }
            "query"
        }
        _ => return None,
    };
    Some((kind, conversation))
}
