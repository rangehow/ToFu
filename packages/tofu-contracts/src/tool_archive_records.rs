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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_id_and_request_builder_enforce_prefix_and_lowercase_hex() {
        let digest = "0123456789abcdef".repeat(4);
        let artifact = format!("tool-{digest}");
        assert!(is_native_id(&artifact));
        assert!(!is_native_id(&digest));
        assert!(!is_native_id(&format!("tool-{}", "A".repeat(64))));
        assert!(!is_native_id("tool-short"));

        let req = request(9, "conv-1", &artifact);
        assert_eq!(req["namespace"], NAMESPACE);
        assert_eq!(req["user_id"], 9);
        assert_eq!(req["key"], format!("conv-1:{artifact}"));
        assert_eq!(req[CONVERSATION], "conv-1");
    }

    #[test]
    fn scope_validates_get_and_put_records_and_rejects_mismatches() {
        let digest_hex = "a".repeat(64);
        let artifact = format!("tool-{digest_hex}");
        let fake_hash = |bytes: &[u8]| format!("sha256:{}", bytes.len());

        let get_req = request(9, "conv-1", &artifact);
        let got = scope(9, "record.get", &get_req, fake_hash).unwrap();
        assert_eq!(got.kind, "query");
        assert_eq!(got.conversation, "conv-1");
        assert_eq!(got.task, None);

        assert!(scope(0, "record.get", &get_req, fake_hash).is_none());
        assert!(scope(8, "record.get", &get_req, fake_hash).is_none());
        assert!(scope(9, "record.delete", &get_req, fake_hash).is_none());

        let mut extra_get = get_req.clone();
        extra_get.insert("value".into(), json!({}));
        assert!(scope(9, "record.get", &extra_get, fake_hash).is_none());

        let mut foreign_tenant = get_req.clone();
        foreign_tenant.insert("tenant_id".into(), json!("t1"));
        assert!(scope(9, "record.get", &foreign_tenant, fake_hash).is_none());

        let mut bad_artifact = request(9, "conv-1", "not-native");
        assert!(scope(9, "record.get", &bad_artifact, fake_hash).is_none());
        bad_artifact.insert("key".into(), json!(format!("other-conv:{artifact}")));
        assert!(scope(9, "record.get", &bad_artifact, fake_hash).is_none());

        let mut put_req = get_req;
        put_req.insert("expected_version".into(), json!(0));
        put_req.insert(
            "value".into(),
            json!({
                "owner_user_id": 9,
                "conversation_id": "conv-1",
                "key": artifact,
                "task_id": "conversation-attempt:att-1",
                "tool_call_id": "call-1",
                "tool_name": "read_file",
                "content": "hello",
                "content_sha256": "sha256:5"
            }),
        );
        let put = scope(9, "record.put", &put_req, fake_hash).unwrap();
        assert_eq!(put.kind, "command");
        assert_eq!(put.conversation, "conv-1");
        assert_eq!(put.task, Some("conversation-attempt:att-1"));

        let mut bad_ver = put_req.clone();
        bad_ver.insert("expected_version".into(), json!(1));
        assert!(scope(9, "record.put", &bad_ver, fake_hash).is_none());

        let mut bad_digest = put_req.clone();
        bad_digest["value"]["content_sha256"] = json!("sha256:999");
        assert!(scope(9, "record.put", &bad_digest, fake_hash).is_none());

        let mut bad_task = put_req.clone();
        bad_task["value"]["task_id"] = json!("wrong-prefix:att-1");
        assert!(scope(9, "record.put", &bad_task, fake_hash).is_none());

        let mut empty_tool = put_req;
        empty_tool["value"]["tool_name"] = json!("");
        assert!(scope(9, "record.put", &empty_tool, fake_hash).is_none());
    }
}
