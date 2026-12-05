//! Scoped native offloads in the existing private tool artifact namespace.
use serde_json::{Map, Value};

pub const NAMESPACE: &str = "subagent_artifact_v1";
pub const CONVERSATION: &str = "tool_archive_conversation_id";

pub struct ArchiveScope<'a> {
    pub kind: &'static str,
    pub conversation: &'a str,
    pub task: Option<&'a str>,
}

pub fn is_native_id(id: &str) -> bool {
    id.strip_prefix("tool-").is_some_and(is_digest)
}

fn is_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn request(owner: u64, conversation: &str, artifact: &str) -> Map<String, Value> {
    Map::from_iter([
        ("namespace".into(), NAMESPACE.into()),
        ("user_id".into(), owner.into()),
        ("key".into(), format!("{conversation}:{artifact}").into()),
        (CONVERSATION.into(), conversation.into()),
    ])
}

pub fn scope<'a>(
    owner: u64,
    operation: &str,
    payload: &'a Map<String, Value>,
    digest: impl FnOnce(&[u8]) -> String,
) -> Option<ArchiveScope<'a>> {
    let conversation = payload.get(CONVERSATION)?.as_str()?;
    if owner == 0
        || payload.get("user_id")?.as_u64()? != owner
        || payload.get("namespace")?.as_str()? != NAMESPACE
        || conversation.is_empty()
        || conversation.chars().count() > 128
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        || payload.keys().any(|key| {
            !matches!(
                key.as_str(),
                "namespace" | "user_id" | "tenant_id" | "key" | CONVERSATION
            ) && !(operation == "record.put"
                && matches!(key.as_str(), "expected_version" | "value"))
        })
    {
        return None;
    }
    let artifact = payload
        .get("key")?
        .as_str()?
        .strip_prefix(conversation)?
        .strip_prefix(':')?;
    if !is_native_id(artifact) {
        return None;
    }
    match operation {
        "record.get" => Some(ArchiveScope {
            kind: "query",
            conversation,
            task: None,
        }),
        "record.put" => {
            let doc = payload.get("value")?.as_object()?;
            let task = doc.get("task_id")?.as_str()?;
            crate::conversation_task_read::attempt_id(task)?;
            let body = doc.get("content")?.as_str()?;
            if payload.get("expected_version")?.as_u64()? != 0
                || doc.get("owner_user_id")?.as_u64()? != owner
                || doc.get("conversation_id")?.as_str()? != conversation
                || doc.get("key")?.as_str()? != artifact
                || !matches!(doc.get("tool_call_id").and_then(Value::as_str), Some(id) if !id.is_empty())
                || !matches!(doc.get("tool_name").and_then(Value::as_str), Some(name) if !name.is_empty())
                || doc.get("content_sha256")?.as_str()? != digest(body.as_bytes())
            {
                return None;
            }
            Some(ArchiveScope {
                kind: "command",
                conversation,
                task: Some(task),
            })
        }
        _ => None,
    }
}
