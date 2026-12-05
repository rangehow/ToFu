//! Working-fact record keys and the owner-only SQLite request boundary.
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

pub const FACTS: &str = "working_facts_v1";
pub const CONSUMERS: &str = "working_fact_consumers_v1";
pub const CONVERSATION: &str = "working_facts_conversation_id";
pub const CONSUMER_TASK: &str = "working_facts_consumer_task_id";
pub const WORKER_ADMISSION: &str = "working_facts_worker_admission";

pub const ATTEMPT_SCOPE: &str = "_workingFactsScope";

const COMMIT_DIGEST: &str = "_commitDigest";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerAdmission {
    pub turn_id: String,
    pub attempt_id: String,
    pub worker_claim: Value,
}

impl WorkerAdmission {
    pub fn valid(&self) -> bool {
        [&self.turn_id, &self.attempt_id]
            .into_iter()
            .all(|id| !id.is_empty() && id.chars().count() <= 128)
            && self
                .worker_claim
                .as_object()
                .is_some_and(|claim| claim.len() == 2)
            && self.worker_claim["worker_id"]
                .as_str()
                .is_some_and(|worker| !worker.is_empty() && worker.chars().count() <= 256)
            && self.worker_claim["fencing_token"]
                .as_i64()
                .is_some_and(|token| token > 0)
    }

    pub fn task_id(&self) -> String {
        format!("conversation-attempt:{}", self.attempt_id)
    }

    pub fn matches_consumer(
        &self,
        request: &Map<String, Value>,
        document: &Map<String, Value>,
    ) -> bool {
        let task = self.task_id();
        let scope = ConsumerExecution {
            task: &task,
            turn: &self.turn_id,
            attempt: &self.attempt_id,
        };
        valid_consumer_task(&task)
            && request.get(CONSUMER_TASK).and_then(Value::as_str) == Some(task.as_str())
            && scope.matches(document)
    }
}

pub fn worker_admission(
    payload: &Map<String, Value>,
) -> Result<Option<WorkerAdmission>, &'static str> {
    let Some(value) = payload.get(WORKER_ADMISSION) else {
        return Ok(None);
    };
    let admission: WorkerAdmission = serde_json::from_value(value.clone())
        .map_err(|_| "Invalid working-fact Worker admission")?;
    if !matches!(
        payload.get("namespace").and_then(Value::as_str),
        Some(FACTS | CONSUMERS)
    ) || !admission.valid()
    {
        return Err("Invalid working-fact Worker admission");
    }
    Ok(Some(admission))
}

/// Carry the authenticated API tenant independently of the selected
/// authority's internal tenant partition.
pub fn capture_attempt_scope(owner: u64, tenant: Option<&str>, conversation: &str) -> Value {
    json!({"owner":owner,"tenant":tenant,"conversationId":conversation})
}

pub fn attempt_tenant<'a>(
    config: &'a Map<String, Value>,
    owner: u64,
    conversation: &str,
) -> Option<Option<&'a str>> {
    let scope = config.get(ATTEMPT_SCOPE)?.as_object()?;
    if scope.len() != 3 || !scope.contains_key("tenant") {
        return None;
    }
    document_tenant(scope, owner, conversation).ok()
}

#[derive(Clone, Copy)]
pub struct ConsumerExecution<'a> {
    pub task: &'a str,
    pub turn: &'a str,
    pub attempt: &'a str,
}

impl ConsumerExecution<'_> {
    fn matches(&self, document: &Map<String, Value>) -> bool {
        [
            ("taskId", self.task),
            ("turnId", self.turn),
            ("attemptId", self.attempt),
        ]
        .into_iter()
        .all(|(field, value)| document.get(field).and_then(Value::as_str) == Some(value))
    }
}

pub struct ScopedRecord<'a> {
    owner: u64,
    tenant: Option<&'a str>,
    conversation: &'a str,
    key: String,
    consumer: Option<ConsumerExecution<'a>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RecordError {
    ScopeMismatch,
    InvalidRecord,
    Full,
    RevisionExhausted,
}

pub struct RecordView<'a> {
    pub document: &'a Map<String, Value>,
    pub revision: i64,
}

pub struct PreparedWrite {
    pub request: Map<String, Value>,
    pub command_id: String,
    version: i64,
    digest: String,
}

impl<'a> ScopedRecord<'a> {
    pub fn new(
        owner: u64,
        tenant: Option<&'a str>,
        conversation: &'a str,
        digest: impl FnOnce(&[u8]) -> String,
    ) -> Self {
        Self {
            owner,
            tenant,
            conversation,
            key: key(owner, tenant, conversation, digest),
            consumer: None,
        }
    }

    pub fn for_consumer(
        owner: u64,
        tenant: Option<&'a str>,
        conversation: &'a str,
        execution: ConsumerExecution<'a>,
        digest: impl Fn(&[u8]) -> String,
    ) -> Result<Self, RecordError> {
        if !valid_consumer_task(execution.task) {
            return Err(RecordError::ScopeMismatch);
        }
        Ok(Self {
            owner,
            tenant,
            conversation,
            key: consumer_key(owner, tenant, conversation, execution.task, digest),
            consumer: Some(execution),
        })
    }

    pub fn request(&self) -> Map<String, Value> {
        let namespace = if self.consumer.is_some() {
            CONSUMERS
        } else {
            FACTS
        };
        let mut payload = Map::from_iter([
            ("user_id".into(), self.owner.into()),
            ("namespace".into(), namespace.into()),
            ("key".into(), self.key.clone().into()),
            (CONVERSATION.into(), self.conversation.into()),
        ]);
        if let Some(execution) = self.consumer {
            payload.insert(CONSUMER_TASK.into(), execution.task.into());
        }
        payload
    }

    pub fn view<'row>(&self, row: &'row Value) -> Result<Option<RecordView<'row>>, RecordError> {
        if row.is_null() {
            return Ok(None);
        }
        let document = row["value"].as_object().ok_or(RecordError::InvalidRecord)?;
        if document_tenant(document, self.owner, self.conversation)? != self.tenant
            || self.consumer.is_some_and(|scope| !scope.matches(document))
        {
            return Err(RecordError::ScopeMismatch);
        }
        let revision = row["version"]
            .as_i64()
            .filter(|value| *value > 0)
            .ok_or(RecordError::InvalidRecord)?;
        Ok(Some(RecordView { document, revision }))
    }

    pub fn into_document(&self, mut row: Value) -> Result<(Map<String, Value>, i64), RecordError> {
        let Some(view) = self.view(&row)? else {
            return Ok((Map::new(), 0));
        };
        let revision = view.revision;
        let Value::Object(document) = std::mem::take(&mut row["value"]) else {
            return Err(RecordError::InvalidRecord);
        };
        Ok((document, revision))
    }

    pub fn prepare_write(
        &self,
        mut document: Map<String, Value>,
        expected_revision: i64,
        digest: impl FnOnce(&[u8]) -> String,
    ) -> Result<PreparedWrite, RecordError> {
        let version = expected_revision
            .checked_add(1)
            .filter(|version| *version > 0)
            .ok_or(RecordError::RevisionExhausted)?;
        if self.consumer.is_some_and(|scope| !scope.matches(&document)) {
            return Err(RecordError::ScopeMismatch);
        }
        document.insert("owner".into(), self.owner.into());
        document.insert("tenant".into(), self.tenant.into());
        document.insert("conversationId".into(), self.conversation.into());
        document.remove(COMMIT_DIGEST);
        // Preserve the pre-seal document bound from the working-facts protocol.
        if serde_json::to_vec(&document)
            .map_err(|_| RecordError::InvalidRecord)?
            .len()
            > max_record_bytes()
        {
            return Err(RecordError::Full);
        }
        let mut payload = json!([self.key, expected_revision, &document]);
        payload.sort_all_objects();
        let encoded = serde_json::to_vec(&payload).map_err(|_| RecordError::InvalidRecord)?;
        let digest = digest(&encoded);
        document.insert(COMMIT_DIGEST.into(), digest.clone().into());
        let mut request = self.request();
        request.insert("expected_version".into(), expected_revision.into());
        request.insert("value".into(), Value::Object(document));
        Ok(PreparedWrite {
            request,
            command_id: format!("working-facts:{digest}"),
            version,
            digest,
        })
    }
}

fn document_tenant<'a>(
    document: &'a Map<String, Value>,
    owner: u64,
    conversation: &str,
) -> Result<Option<&'a str>, RecordError> {
    if document.get("owner").and_then(Value::as_u64) != Some(owner)
        || document.get("conversationId").and_then(Value::as_str) != Some(conversation)
    {
        return Err(RecordError::ScopeMismatch);
    }
    match document.get("tenant") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(tenant)) => Ok(Some(tenant.as_str())),
        _ => Err(RecordError::ScopeMismatch),
    }
}

impl PreparedWrite {
    pub fn matches_receipt(&self, receipt: &Value) -> bool {
        receipt["version"] == self.version
    }

    pub fn matches_readback(&self, record: &Value) -> bool {
        self.matches_receipt(record) && record["value"][COMMIT_DIGEST] == self.digest
    }
}

fn max_record_bytes() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let contract: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/working_facts_v1.schema.json"
        )))
        .expect("working facts contract");
        contract["x-limits"]["maxRecordBytes"]
            .as_u64()
            .expect("working facts document limit") as usize
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(bytes: &[u8]) -> String {
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn attempt_scope_distinguishes_the_api_tenant_from_an_absent_scope() {
        let mut config = Map::new();
        assert_eq!(attempt_tenant(&config, 7, "conversation"), None);
        config.insert(
            ATTEMPT_SCOPE.into(),
            capture_attempt_scope(7, None, "conversation"),
        );
        assert_eq!(attempt_tenant(&config, 7, "conversation"), Some(None));
        assert_eq!(attempt_tenant(&config, 8, "conversation"), None);
        config.insert(
            ATTEMPT_SCOPE.into(),
            capture_attempt_scope(7, Some("tenant"), "conversation"),
        );
        assert_eq!(
            attempt_tenant(&config, 7, "conversation"),
            Some(Some("tenant"))
        );
        assert_eq!(attempt_tenant(&config, 7, "foreign"), None);
    }

    #[test]
    fn consumer_writes_preserve_the_legacy_key_and_bind_the_exact_attempt() {
        let execution = ConsumerExecution {
            task: "conversation-attempt:attempt",
            turn: "turn",
            attempt: "attempt",
        };
        let scope =
            ScopedRecord::for_consumer(7, None, "conversation", execution, encoded).unwrap();
        let request = scope.request();
        assert_eq!(
            request["key"],
            r#"[7,null,"conversation"]:"conversation-attempt:attempt""#
        );
        assert_eq!(
            sqlite_scope(7, "record.get", &request, encoded),
            Some(("query", "conversation"))
        );
        let document =
            json!({"taskId":execution.task,"turnId":execution.turn,"attemptId":execution.attempt});
        let mut write = scope
            .prepare_write(document.as_object().unwrap().clone(), 0, encoded)
            .unwrap();
        assert_eq!(sqlite_scope(7, "record.put", &write.request, encoded), None);
        write.request.insert(
            WORKER_ADMISSION.into(),
            json!({
                "turn_id":execution.turn, "attempt_id":execution.attempt,
                "worker_claim":{"worker_id":"worker","fencing_token":1}
            }),
        );
        assert_eq!(
            sqlite_scope(7, "record.put", &write.request, encoded),
            Some(("command", "conversation"))
        );
        let retained = json!({"value":write.request["value"],"version":1});
        assert!(write.matches_readback(&retained));
        write.request.get_mut("value").unwrap()["attemptId"] = json!("superseded");
        assert_eq!(sqlite_scope(7, "record.put", &write.request, encoded), None);
    }

    #[test]
    fn scopes_preserve_the_existing_key_and_require_both_receipt_fields() {
        let scope = ScopedRecord::new(7, None, "conversation", encoded);
        assert_eq!(scope.request()["key"], r#"[7,null,"conversation"]"#);
        assert!(scope.view(&Value::Null).unwrap().is_none());
        let document = json!({ "facts": {"b": "second", "a": "first"} });
        let write = scope
            .prepare_write(document.as_object().unwrap().clone(), 2, encoded)
            .unwrap();
        let mut retained = json!({ "value": write.request["value"], "version": 3 });
        assert!(write.matches_readback(&retained));
        assert_eq!(scope.view(&retained).unwrap().unwrap().revision, 3);
        retained["version"] = 4.into();
        assert!(!write.matches_readback(&retained));
        retained["version"] = 3.into();
        retained["value"][COMMIT_DIGEST] = "another write".into();
        assert!(write.matches_receipt(&retained));
        assert!(!write.matches_readback(&retained));
        retained["value"]["tenant"] = "foreign".into();
        assert!(matches!(
            scope.view(&retained),
            Err(RecordError::ScopeMismatch)
        ));
    }
}

pub fn owns(payload: &Map<String, Value>) -> bool {
    matches!(
        payload.get("namespace").and_then(Value::as_str),
        Some(FACTS | CONSUMERS)
    ) || payload.contains_key(CONVERSATION)
        || payload.contains_key(WORKER_ADMISSION)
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

fn valid_consumer_task(task: &str) -> bool {
    !task.is_empty() && task.chars().count() <= 128
}

pub fn consumer_key(
    owner: u64,
    tenant: Option<&str>,
    conversation: &str,
    task: &str,
    digest: impl Fn(&[u8]) -> String,
) -> String {
    let prefix = key(owner, tenant, conversation, &digest);
    consumer_key_from_prefix(&prefix, task, digest)
}

fn consumer_key_from_prefix(
    prefix: &str,
    task: &str,
    digest: impl FnOnce(&[u8]) -> String,
) -> String {
    let task = serde_json::to_vec(task).expect("working-fact consumer task ID is serializable");
    format!("{prefix}:{}", digest(&task))
}

pub fn sqlite_scope<'a>(
    owner: u64,
    operation: &str,
    payload: &'a Map<String, Value>,
    digest: impl Fn(&[u8]) -> String,
) -> Option<(&'static str, &'a str)> {
    let conversation = payload.get(CONVERSATION)?.as_str()?;
    if owner == 0
        || payload.get("user_id")?.as_u64()? != owner
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        || conversation.is_empty()
        || conversation.chars().count() > 128
        || (operation != "record.put" && payload.contains_key(WORKER_ADMISSION))
    {
        return None;
    }
    let key = key(owner, None, conversation, &digest);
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
        (CONSUMERS, "record.get" | "record.put") => {
            let task = payload.get(CONSUMER_TASK)?.as_str()?;
            if !valid_consumer_task(task)
                || payload.get("key")?.as_str()? != consumer_key_from_prefix(&key, task, digest)
            {
                return None;
            }
            if operation == "record.get" {
                "query"
            } else {
                let admission = worker_admission(payload).ok().flatten()?;
                let document = payload.get("value")?.as_object()?;
                if document_tenant(document, owner, conversation)
                    .ok()?
                    .is_some()
                    || !admission.matches_consumer(payload, document)
                    || payload.get("expected_version")?.as_u64().is_none()
                {
                    return None;
                }
                "command"
            }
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
