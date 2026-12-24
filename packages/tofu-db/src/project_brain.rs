//! Owner-scoped Project Brain projection and immutable semantic event stream.
//!
//! A digest-keyed blob-capable projection carries complete current state while
//! every accepted transition is chunked into the stream family in the same
//! authority transaction. Exact project identity remains inside the projection
//! so hash collisions fail closed. This module is the sole physical owner.

use std::collections::{HashMap, HashSet};
use std::io;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{
    MAX_PROJECT_BRAIN_NARRATIVE_TEXT_BYTES, MAX_PROJECT_BRAIN_PROJECT_KEY_CHARACTERS,
    PROJECT_BRAIN_CHECKPOINT_NAMESPACE, PROJECT_BRAIN_DOCUMENT_NAMESPACE,
    PROJECT_BRAIN_EVENT_CHECKPOINT_TAIL, PROJECT_BRAIN_EVENT_CHECKPOINT_THRESHOLD,
    PROJECT_BRAIN_EVENT_INDEX_NAMESPACE, PROJECT_BRAIN_UPDATED_INDEX_NAMESPACE,
};
use crate::stream::{StreamEvent, StreamKey};
use crate::versioned_document::{self, PutRequest};

#[path = "project_brain_recovery.rs"]
pub(crate) mod recovery;

const LOGICAL_NAMESPACE: &str = "project_brain_projects";
const STREAM_DOMAIN: &str = "project_brain";
const EVENT_CHUNK_MAGIC: &[u8; 8] = b"TDBPBE01";
const EVENT_CHUNK_HEADER_BYTES: usize = 8 + 8 + 4 + 4 + 4 + 32;
const EVENT_CHUNK_BYTES: usize =
    crate::generated_tofudb_ir::MAX_STREAM_EVENT_BYTES - EVENT_CHUNK_HEADER_BYTES;
const PROJECT_BRAIN_VERSION: u64 = 1;

#[cfg(test)]
thread_local! {
    static PROJECTION_HYDRATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn projection_hydrations() -> usize {
    PROJECTION_HYDRATIONS.with(std::cell::Cell::get)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandAction {
    WorkStart,
    WorkRefine,
    WorkChange,
    WorkFinish,
    NarrativeAdd,
    CheckerRegister,
    CheckerResult,
    DecisionPromote,
    WatchAdd,
    WatchUpdate,
    WatchDelete,
    CursorPrepare,
    CursorConfirm,
}

pub(crate) struct CommandRequest {
    pub project_key: String,
    pub action: CommandAction,
    pub payload: Map<String, Value>,
    pub timestamp: u64,
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_array<const N: usize>(bytes: &[u8], offset: usize, message: &str) -> io::Result<[u8; N]> {
    offset
        .checked_add(N)
        .and_then(|end| bytes.get(offset..end))
        .ok_or_else(|| invalid_data(message))?
        .try_into()
        .map_err(|_| invalid_data(message))
}

fn read_u32_be(bytes: &[u8], offset: usize, message: &str) -> io::Result<u32> {
    Ok(u32::from_be_bytes(read_array(bytes, offset, message)?))
}

fn read_u64_be(bytes: &[u8], offset: usize, message: &str) -> io::Result<u64> {
    Ok(u64::from_be_bytes(read_array(bytes, offset, message)?))
}

fn conflict(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, message)
}

fn payload_too_large(message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("storage_payload_too_large: {message}"),
    )
}

pub(crate) fn normalize_project_key(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.chars().count() > MAX_PROJECT_BRAIN_PROJECT_KEY_CHARACTERS {
        return None;
    }
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn project_digest(project_key: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-db:project-brain:v1\0");
    hasher.update(project_key.as_bytes());
    hasher.finalize().into()
}

fn document_key(transaction: &AuthorityTransaction, project_key: &str) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_DOCUMENT_NAMESPACE,
        &project_digest(project_key),
    )
}

fn checkpoint_key(transaction: &AuthorityTransaction, project_key: &str) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_CHECKPOINT_NAMESPACE,
        &project_digest(project_key),
    )
}

fn event_index_key(
    transaction: &AuthorityTransaction,
    project_key: &str,
    logical_sequence: u64,
) -> io::Result<EntityKey> {
    let mut key = Vec::with_capacity(40);
    key.extend_from_slice(&project_digest(project_key));
    key.extend_from_slice(&logical_sequence.to_be_bytes());
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_EVENT_INDEX_NAMESPACE,
        &key,
    )
}

fn stream_key(transaction: &AuthorityTransaction, project_key: &str) -> io::Result<StreamKey> {
    StreamKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        STREAM_DOMAIN,
        &project_digest(project_key),
    )
}

fn updated_index_key(
    transaction: &AuthorityTransaction,
    project_key: &str,
    updated_at: u64,
) -> io::Result<EntityKey> {
    let mut key = Vec::with_capacity(40);
    key.extend_from_slice(&(u64::MAX - updated_at).to_be_bytes());
    key.extend_from_slice(&project_digest(project_key));
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_UPDATED_INDEX_NAMESPACE,
        &key,
    )
}

fn updated_index_range(transaction: &AuthorityTransaction) -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_UPDATED_INDEX_NAMESPACE,
        b"",
    )
}

fn document_range(transaction: &AuthorityTransaction) -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_DOCUMENT_NAMESPACE,
        b"",
    )
}

/// Exact project identity of one scanned document, read from its envelope
/// header without fetching the projection. A digest that does not match the
/// recorded key fails closed instead of aliasing another project.
fn stored_project_key(
    transaction: &AuthorityTransaction,
    physical: &EntityKey,
    document: &[u8],
) -> io::Result<String> {
    let project_key = versioned_document::stored_document_logical_key(document, LOGICAL_NAMESPACE)?;
    if document_key(transaction, &project_key)? != *physical {
        return Err(invalid_data("Project Brain document identity differs"));
    }
    Ok(project_key)
}

fn empty_projection(owner_user_id: u64, project_key: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("version".to_owned(), json!(PROJECT_BRAIN_VERSION));
    map.insert("ownerUserId".to_owned(), json!(owner_user_id));
    map.insert("projectKey".to_owned(), json!(project_key));
    map.insert("headSequence".to_owned(), json!(0));
    map.insert("checkpointSequence".to_owned(), json!(0));
    map.insert("workItems".to_owned(), json!([]));
    map.insert("narratives".to_owned(), json!([]));
    map.insert("charter".to_owned(), json!({"decisions": []}));
    map.insert("checkers".to_owned(), json!([]));
    map.insert("watch".to_owned(), json!([]));
    map.insert("cursors".to_owned(), json!({}));
    map
}

fn load_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
) -> io::Result<Map<String, Value>> {
    #[cfg(test)]
    PROJECTION_HYDRATIONS.with(|count| count.set(count.get() + 1));
    let key = document_key(transaction, project_key)?;
    let Some(value) = versioned_document::get_decoded_value_with_blob_owner_bounded(
        database,
        transaction,
        &key,
        LOGICAL_NAMESPACE,
        project_key,
        transaction.owner_user_id(),
        usize::MAX,
    )?
    else {
        return Ok(empty_projection(transaction.owner_user_id(), project_key));
    };
    let Value::Object(projection) = value else {
        return Err(invalid_data("Project Brain projection is invalid"));
    };
    validate_stored_projection(projection, transaction, project_key)
}

fn parse_stored_projection(
    raw: &[u8],
    transaction: &AuthorityTransaction,
    project_key: &str,
) -> io::Result<Map<String, Value>> {
    let projection = serde_json::from_slice::<Map<String, Value>>(raw)
        .map_err(|_| invalid_data("Project Brain projection is invalid"))?;
    validate_stored_projection(projection, transaction, project_key)
}

fn validate_stored_projection(
    mut projection: Map<String, Value>,
    transaction: &AuthorityTransaction,
    project_key: &str,
) -> io::Result<Map<String, Value>> {
    if projection.get("version").and_then(Value::as_u64) != Some(PROJECT_BRAIN_VERSION)
        || projection.get("ownerUserId").and_then(Value::as_u64)
            != Some(transaction.owner_user_id())
        || projection.get("projectKey").and_then(Value::as_str) != Some(project_key)
    {
        return Err(invalid_data("Project Brain projection ownership mismatch"));
    }
    projection.remove("attention");
    Ok(projection)
}

fn save_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    projection: &Map<String, Value>,
    timestamp: u64,
) -> io::Result<()> {
    let previous_updated_at = projection.get("_updatedAt").and_then(Value::as_u64);
    let mut stored_projection = projection.clone();
    stored_projection.insert("_updatedAt".to_owned(), Value::from(timestamp));
    let value_json = serde_json::to_vec(&Value::Object(stored_projection))
        .map_err(|_| invalid_data("Project Brain projection cannot be encoded"))?;
    versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key: document_key(transaction, project_key)?,
            namespace: LOGICAL_NAMESPACE.to_owned(),
            logical_key: project_key.to_owned(),
            value_json,
            expected_version: None,
            updated_at_ms: timestamp.max(1),
        },
        transaction.owner_user_id(),
        usize::MAX,
    )?;
    if let Some(previous_updated_at) = previous_updated_at {
        let previous_key = updated_index_key(transaction, project_key, previous_updated_at)?;
        database.entity_delete(transaction, previous_key)?;
    }
    recovery::save_summary(database, transaction, project_key, projection)?;
    let current_key = updated_index_key(transaction, project_key, timestamp)?;
    database.entity_put(transaction, current_key, project_key.as_bytes().to_vec())?;
    Ok(())
}

fn save_checkpoint(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    projection: &Map<String, Value>,
    timestamp: u64,
) -> io::Result<()> {
    let value_json = serde_json::to_vec(&Value::Object(projection.clone()))
        .map_err(|_| invalid_data("Project Brain checkpoint cannot be encoded"))?;
    versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key: checkpoint_key(transaction, project_key)?,
            namespace: "project_brain_checkpoints".to_owned(),
            logical_key: project_key.to_owned(),
            value_json,
            expected_version: None,
            updated_at_ms: timestamp.max(1),
        },
        transaction.owner_user_id(),
        usize::MAX,
    )?;
    Ok(())
}

fn required_text<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    maximum: usize,
) -> io::Result<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.chars().count() <= maximum)
        .ok_or_else(|| invalid_input("Invalid Project Brain text field"))
}

fn required_u64(
    object: &Map<String, Value>,
    key: &str,
    minimum: u64,
    maximum: u64,
) -> io::Result<u64> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .filter(|value| (minimum..=maximum).contains(value))
        .ok_or_else(|| invalid_input("Invalid Project Brain integer field"))
}

fn string_list(
    value: Option<&Value>,
    maximum_items: usize,
    maximum_characters: usize,
) -> io::Result<Vec<Value>> {
    let values = value
        .and_then(Value::as_array)
        .filter(|values| values.len() <= maximum_items)
        .ok_or_else(|| invalid_input("Invalid Project Brain string list"))?;
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|value| !value.is_empty() && value.chars().count() <= maximum_characters)
                .map(|value| Value::String(value.to_owned()))
                .ok_or_else(|| invalid_input("Invalid Project Brain string-list item"))
        })
        .collect()
}

fn artifacts(value: Option<&Value>) -> io::Result<Vec<Value>> {
    let values = value
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_input("Invalid Project Brain artifacts"))?;
    values
        .iter()
        .map(|value| {
            let raw = value
                .as_object()
                .ok_or_else(|| invalid_input("Invalid Project Brain artifact"))?;
            let id = required_text(raw, "id", 256)?;
            let title = raw.get("title").and_then(Value::as_str).unwrap_or("");
            let format = raw.get("format").and_then(Value::as_str).unwrap_or("");
            let path = raw.get("path").and_then(Value::as_str).unwrap_or("");
            if title.chars().count() > 500
                || format.chars().count() > 128
                || path.chars().count() > 4096
            {
                return Err(invalid_input("Invalid Project Brain artifact"));
            }
            Ok(json!({"id": id, "title": title, "format": format, "path": path}))
        })
        .collect()
}

fn validated_work_item(value: &Map<String, Value>) -> io::Result<Value> {
    let task_id = required_text(value, "taskId", 256)?;
    let work_id = required_text(value, "id", 128)?;
    let expected_id = format!("pw_{:x}", Sha256::digest(task_id.as_bytes()));
    if work_id != &expected_id[..27] {
        return Err(invalid_input("Project work id is not deterministic"));
    }
    let trigger = required_text(value, "trigger", 32)?;
    if !matches!(trigger, "todo_write" | "file_write" | "isolated_workspace") {
        return Err(invalid_input("Invalid Project work trigger"));
    }
    if required_text(value, "status", 32)? != "active" {
        return Err(invalid_input("New Project work must be active"));
    }
    let result_summary = value
        .get("resultSummary")
        .and_then(Value::as_str)
        .filter(|value| value.chars().count() <= 4000)
        .ok_or_else(|| invalid_input("Invalid Project work resultSummary"))?;
    if value
        .get("finishedAt")
        .is_some_and(|value| !value.is_null())
    {
        return Err(invalid_input("New Project work cannot be terminal"));
    }
    let priority = required_u64(value, "_titlePriority", 1, 1000)?;
    let refined = value
        .get("_titleRefined")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!({
        "id": work_id,
        "taskId": task_id,
        "conversationId": required_text(value, "conversationId", 256)?,
        "title": required_text(value, "title", 500)?,
        "trigger": trigger,
        "status": "active",
        "changedPaths": string_list(value.get("changedPaths"), usize::MAX, 4096)?,
        "artifacts": artifacts(value.get("artifacts"))?,
        "resultSummary": result_summary,
        "startedAt": required_u64(value, "startedAt", 0, u64::MAX)?,
        "finishedAt": Value::Null,
        "_titlePriority": priority,
        "_titleRefined": refined,
    }))
}

fn validated_checker(value: &Map<String, Value>) -> io::Result<Value> {
    let argv = string_list(value.get("argv"), 32, 4096)?;
    let path_globs = string_list(value.get("pathGlobs"), 64, 4096)?;
    if argv.is_empty() || path_globs.is_empty() || !value["enabled"].is_boolean() {
        return Err(invalid_input("Invalid Checker definition"));
    }
    Ok(json!({
        "checkerId": required_text(value, "checkerId", 128)?,
        "version": required_u64(value, "version", 1, u64::MAX)?,
        "label": required_text(value, "label", 256)?,
        "argv": argv,
        "cwd": required_text(value, "cwd", 4096)?,
        "pathGlobs": path_globs,
        "timeoutMs": required_u64(value, "timeoutMs", 100, 3_600_000)?,
        "enabled": value["enabled"],
    }))
}

fn validated_watch_item(value: &Map<String, Value>) -> io::Result<Value> {
    let status = required_text(value, "status", 32)?;
    if !matches!(status, "active" | "resolved") {
        return Err(invalid_input("Invalid Project Watch status"));
    }
    let latest_result = match value.get("latestResult") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Object(latest)) => {
            let text = latest.get("text").and_then(Value::as_str).unwrap_or("");
            let trigger = latest.get("trigger").and_then(Value::as_str).unwrap_or("");
            if text.chars().count() > 4000 || trigger.chars().count() > 64 {
                return Err(invalid_input("Invalid Project Watch latestResult"));
            }
            json!({
                "text": text,
                "trigger": trigger,
                "timestamp": required_u64(latest, "timestamp", 0, u64::MAX)?,
            })
        }
        Some(_) => return Err(invalid_input("Invalid Project Watch latestResult")),
    };
    Ok(json!({
        "id": required_text(value, "id", 128)?,
        "kind": required_text(value, "kind", 64)?,
        "text": required_text(value, "text", 4000)?,
        "status": status,
        "sourceConversationId": value.get("sourceConversationId").and_then(Value::as_str).unwrap_or("").chars().take(256).collect::<String>(),
        "createdAt": required_u64(value, "createdAt", 0, u64::MAX)?,
        "updatedAt": required_u64(value, "updatedAt", 0, u64::MAX)?,
        "latestResult": latest_result,
    }))
}

fn checker_exists(projection: &Map<String, Value>, checker_id: &str, version: u64) -> bool {
    projection["checkers"].as_array().is_some_and(|checkers| {
        checkers.iter().any(|checker| {
            checker.get("checkerId").and_then(Value::as_str) == Some(checker_id)
                && checker.get("version").and_then(Value::as_u64) == Some(version)
        })
    })
}

fn watch_index(projection: &Map<String, Value>, item_id: &str) -> Option<usize> {
    projection["watch"].as_array().and_then(|items| {
        items
            .iter()
            .position(|item| item.get("id").and_then(Value::as_str) == Some(item_id))
    })
}

fn work_index(projection: &Map<String, Value>, work_id: &str) -> Option<usize> {
    projection
        .get("workItems")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .position(|item| item.get("id").and_then(Value::as_str) == Some(work_id))
        })
}

/// A server restart drain ends a work item `interrupted`: its resumed attempt is
/// a new physical task with its own work item, so the status is terminal.
fn is_terminal_work_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("completed" | "failed" | "cancelled" | "interrupted")
    )
}

/// Before `interrupted` existed a restart drain was recorded `cancelled`; the
/// caller sends `interrupted` only from the attempt's own restart evidence.
fn interruption_supersedes(current: Option<&str>, status: &str) -> bool {
    current == Some("cancelled") && status == "interrupted"
}

fn ordered_work_items(items: &[Value]) -> Vec<Value> {
    let mut active = items
        .iter()
        .filter(|item| item.get("status").and_then(Value::as_str) == Some("active"))
        .cloned()
        .collect::<Vec<_>>();
    let mut terminal = items
        .iter()
        .filter(|item| is_terminal_work_status(item.get("status").and_then(Value::as_str)))
        .cloned()
        .collect::<Vec<_>>();
    active.sort_by_key(|item| item.get("startedAt").and_then(Value::as_u64).unwrap_or(0));
    terminal.sort_by_key(|item| item.get("finishedAt").and_then(Value::as_u64).unwrap_or(0));
    active.into_iter().chain(terminal).collect()
}

fn bounded_utf8(value: &str, maximum_bytes: usize) -> String {
    let trimmed = value.trim();
    if trimmed.len() <= maximum_bytes {
        return trimmed.to_owned();
    }
    let mut end = maximum_bytes;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_owned()
}

fn append_narrative(
    projection: &mut Map<String, Value>,
    sequence: u64,
    kind: &str,
    text: &str,
    timestamp: u64,
    work_id: &str,
    conversation_id: &str,
) -> io::Result<()> {
    let kind = kind.chars().take(64).collect::<String>();
    let mut entry = Map::new();
    entry.insert("sequence".to_owned(), json!(sequence));
    entry.insert(
        "kind".to_owned(),
        json!(if kind.is_empty() { "note" } else { &kind }),
    );
    entry.insert(
        "text".to_owned(),
        json!(bounded_utf8(text, MAX_PROJECT_BRAIN_NARRATIVE_TEXT_BYTES)),
    );
    entry.insert("timestamp".to_owned(), json!(timestamp));
    if !work_id.is_empty() {
        entry.insert("workId".to_owned(), Value::String(work_id.to_owned()));
    }
    if !conversation_id.is_empty() {
        entry.insert(
            "conversationId".to_owned(),
            Value::String(conversation_id.to_owned()),
        );
    }
    let narratives = projection
        .get_mut("narratives")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid_data("Project Brain narratives are malformed"))?;
    narratives.push(Value::Object(entry));
    Ok(())
}

fn public_work_item(item: &Map<String, Value>) -> Value {
    let mut public = Map::new();
    for key in [
        "id",
        "taskId",
        "conversationId",
        "title",
        "trigger",
        "status",
        "changedPaths",
        "artifacts",
        "resultSummary",
        "startedAt",
        "finishedAt",
    ] {
        public.insert(
            key.to_owned(),
            item.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(public)
}

fn public_work_items(projection: &Map<String, Value>, active_only: bool) -> io::Result<Vec<Value>> {
    Ok(projection
        .get("workItems")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_data("Project Brain work items are malformed"))?
        .iter()
        .filter(|item| !active_only || item.get("status").and_then(Value::as_str) == Some("active"))
        .filter_map(Value::as_object)
        .map(public_work_item)
        .collect())
}

fn public_projection(projection: &Map<String, Value>) -> io::Result<Value> {
    let work_items = public_work_items(projection, false)?;
    Ok(json!({
        "version": projection.get("version").and_then(Value::as_u64).unwrap_or(PROJECT_BRAIN_VERSION),
        "ownerUserId": projection.get("ownerUserId").and_then(Value::as_u64).unwrap_or(0),
        "projectKey": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "headSequence": projection.get("headSequence").and_then(Value::as_u64).unwrap_or(0),
        "checkpointSequence": projection.get("checkpointSequence").and_then(Value::as_u64).unwrap_or(0),
        "workItems": work_items,
        "narratives": projection.get("narratives").cloned().unwrap_or_else(|| json!([])),
        "charter": projection.get("charter").cloned().unwrap_or_else(|| json!({"decisions": []})),
        "checkers": projection.get("checkers").cloned().unwrap_or_else(|| json!([])),
        "watch": projection.get("watch").cloned().unwrap_or_else(|| json!([])),
    }))
}

fn append_event(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    event: &Value,
    logical_sequence: u64,
    timestamp: u64,
) -> io::Result<(u64, u64)> {
    let encoded = serde_json::to_vec(event)
        .map_err(|_| invalid_data("Project Brain event cannot be encoded"))?;
    let chunk_count = encoded.len().div_ceil(EVENT_CHUNK_BYTES).max(1);
    let chunk_count_u32 = u32::try_from(chunk_count)
        .map_err(|_| payload_too_large("Project Brain event has too many chunks"))?;
    let total_bytes = u32::try_from(encoded.len())
        .map_err(|_| payload_too_large("Project Brain event is too large"))?;
    let digest = blake3::hash(&encoded);
    let mut events = Vec::with_capacity(chunk_count);
    for (index, chunk) in encoded.chunks(EVENT_CHUNK_BYTES).enumerate() {
        let mut payload = Vec::with_capacity(EVENT_CHUNK_HEADER_BYTES + chunk.len());
        payload.extend_from_slice(EVENT_CHUNK_MAGIC);
        payload.extend_from_slice(&logical_sequence.to_be_bytes());
        payload.extend_from_slice(&(index as u32).to_be_bytes());
        payload.extend_from_slice(&chunk_count_u32.to_be_bytes());
        payload.extend_from_slice(&total_bytes.to_be_bytes());
        payload.extend_from_slice(digest.as_bytes());
        payload.extend_from_slice(chunk);
        events.push(StreamEvent::new(
            i64::try_from(timestamp)
                .map_err(|_| invalid_input("Project Brain timestamp overflow"))?,
            "semantic_event_chunk",
            payload,
        )?);
    }
    let key = stream_key(transaction, project_key)?;
    let next = database.transaction_stream_next_sequence(transaction, &key)?;
    let last = next
        .checked_add(chunk_count as u64 - 1)
        .ok_or_else(|| invalid_data("Project Brain physical sequence overflow"))?;
    database.stream_append(transaction, key, next, events)?;
    let mut position = Vec::with_capacity(16);
    position.extend_from_slice(&next.to_be_bytes());
    position.extend_from_slice(&last.to_be_bytes());
    database.entity_put(
        transaction,
        event_index_key(transaction, project_key, logical_sequence)?,
        position,
    )?;
    Ok((next, last))
}

fn decode_event_chunks(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: &StreamKey,
    first_physical_sequence: u64,
) -> io::Result<(Value, u64)> {
    let first_page =
        database.stream_read_in_transaction(transaction, key, first_physical_sequence, 1)?;
    let first = first_page
        .events
        .first()
        .ok_or_else(|| invalid_data("Project Brain event chunk is missing"))?;
    let header = first.event.payload.as_slice();
    if first.sequence != first_physical_sequence
        || first.event.event_type != "semantic_event_chunk"
        || header.len() < EVENT_CHUNK_HEADER_BYTES
        || &header[..8] != EVENT_CHUNK_MAGIC
    {
        return Err(invalid_data(
            "Project Brain event chunk header is malformed",
        ));
    }
    let logical_sequence = read_u64_be(header, 8, "Project Brain event chunk header is malformed")?;
    let first_chunk_index =
        read_u32_be(header, 16, "Project Brain event chunk header is malformed")?;
    let chunk_count =
        read_u32_be(header, 20, "Project Brain event chunk header is malformed")? as usize;
    let total_bytes =
        read_u32_be(header, 24, "Project Brain event chunk header is malformed")? as usize;
    let digest: [u8; 32] = read_array(header, 28, "Project Brain event chunk header is malformed")?;
    if first_chunk_index != 0
        || chunk_count == 0
        || total_bytes == 0
        || chunk_count != total_bytes.div_ceil(EVENT_CHUNK_BYTES)
    {
        return Err(invalid_data(
            "Project Brain event chunk bounds are malformed",
        ));
    }
    let next = first_physical_sequence
        .checked_add(chunk_count as u64)
        .ok_or_else(|| invalid_data("Project Brain physical sequence overflow"))?;
    // Physical pages may stop before the logical event's end. Grow only from
    // verified chunks, never an untrusted header's declared allocation size.
    let mut encoded = Vec::new();
    let mut index = 0_usize;
    while index < chunk_count {
        let page = database.stream_read_in_transaction(
            transaction,
            key,
            first_physical_sequence + index as u64,
            (chunk_count - index).min(crate::generated_tofudb_ir::MAX_STREAM_READ_EVENTS),
        )?;
        if page.events.is_empty() {
            return Err(invalid_data("Project Brain event chunks are incomplete"));
        }
        for chunk in &page.events {
            let payload = chunk.event.payload.as_slice();
            let expected_bytes = (total_bytes - encoded.len()).min(EVENT_CHUNK_BYTES);
            if index >= chunk_count
                || chunk.sequence != first_physical_sequence + index as u64
                || chunk.event.event_type != "semantic_event_chunk"
                || payload.len() != EVENT_CHUNK_HEADER_BYTES + expected_bytes
                || &payload[..8] != EVENT_CHUNK_MAGIC
                || read_u64_be(
                    payload,
                    8,
                    "Project Brain event chunk sequence is malformed",
                )? != logical_sequence
                || read_u32_be(
                    payload,
                    16,
                    "Project Brain event chunk sequence is malformed",
                )? as usize
                    != index
                || read_u32_be(
                    payload,
                    20,
                    "Project Brain event chunk sequence is malformed",
                )? as usize
                    != chunk_count
                || read_u32_be(
                    payload,
                    24,
                    "Project Brain event chunk sequence is malformed",
                )? as usize
                    != total_bytes
                || payload[28..60] != digest
            {
                return Err(invalid_data(
                    "Project Brain event chunk sequence is malformed",
                ));
            }
            encoded.try_reserve(expected_bytes).map_err(|_| {
                crate::resource_exhaustion::reservation_failure(
                    "Project Brain event allocation failed",
                )
            })?;
            encoded.extend_from_slice(&payload[EVENT_CHUNK_HEADER_BYTES..]);
            index += 1;
        }
    }
    if encoded.len() != total_bytes || blake3::hash(&encoded).as_bytes() != &digest {
        return Err(invalid_data("Project Brain event chunk digest differs"));
    }
    let event: Value = serde_json::from_slice(&encoded)
        .map_err(|_| invalid_data("Project Brain event JSON is malformed"))?;
    Ok((event, next))
}

fn install_checkpoint_if_due(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    projection: &mut Map<String, Value>,
    timestamp: u64,
) -> io::Result<()> {
    let head = projection
        .get("headSequence")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Project Brain head sequence is malformed"))?;
    let checkpoint = projection
        .get("checkpointSequence")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Project Brain checkpoint sequence is malformed"))?;
    if head.saturating_sub(checkpoint) < PROJECT_BRAIN_EVENT_CHECKPOINT_THRESHOLD {
        return Ok(());
    }
    let checkpoint_sequence = head
        .checked_add(1)
        .ok_or_else(|| invalid_data("Project Brain checkpoint sequence overflow"))?;
    projection.insert("headSequence".to_owned(), Value::from(checkpoint_sequence));
    projection.insert(
        "checkpointSequence".to_owned(),
        Value::from(checkpoint_sequence),
    );
    save_checkpoint(database, transaction, project_key, projection, timestamp)?;
    let snapshot_bytes = serde_json::to_vec(&Value::Object(projection.clone()))
        .map_err(|_| invalid_data("Project Brain checkpoint cannot be encoded"))?;
    let checkpoint_event = json!({
        "ownerUserId": transaction.owner_user_id(),
        "projectKey": project_key,
        "projectSequence": checkpoint_sequence,
        "kind": "projection_checkpoint",
        "timestamp": timestamp,
        "payload": {
            "snapshotDigest": blake3::hash(&snapshot_bytes).to_hex().to_string(),
            "snapshotBytes": snapshot_bytes.len(),
        },
    });
    append_event(
        database,
        transaction,
        project_key,
        &checkpoint_event,
        checkpoint_sequence,
        timestamp,
    )?;

    let retain_logical_sequence = checkpoint_sequence
        .checked_sub(PROJECT_BRAIN_EVENT_CHECKPOINT_TAIL)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| invalid_data("Project Brain retained-tail sequence underflow"))?;
    let digest = project_digest(project_key);
    let index_start = EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_EVENT_INDEX_NAMESPACE,
        &digest,
    )?;
    let mut index_end_bytes = Vec::with_capacity(40);
    index_end_bytes.extend_from_slice(&digest);
    index_end_bytes.extend_from_slice(&retain_logical_sequence.to_be_bytes());
    let index_end = EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_EVENT_INDEX_NAMESPACE,
        &index_end_bytes,
    )?;
    retire_event_indexes(database, transaction, &index_start, &index_end)
}

/// Retires a project's event index rows below a checkpoint's retained tail with
/// exact tombstones: a structural range retirement would drain the
/// authority-wide overlay under the writer before this commit. Every index key
/// of a project has the length of `end`, so the transaction's own overlay
/// envelope room (`entity_overlay_delta_room`) sets how many tombstones fit.
/// The scan reads one row past that budget, and its pages are the witnesses
/// that refuse a commit racing an insertion into the range. Rows the envelope
/// cannot carry keep the structural retirement.
fn retire_event_indexes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    start: &EntityKey,
    end: &EntityKey,
) -> io::Result<()> {
    let room = database.entity_overlay_delta_room(transaction);
    let budget = room / crate::entity::overlay_write_bytes(end.encoded().len(), None);
    let mut rows = Vec::new();
    let mut cursor = start.clone();
    loop {
        let limit =
            (budget + 1 - rows.len()).min(crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS);
        let page = database.entity_scan(transaction, &cursor, end, limit)?;
        let exhausted = page.len() < limit;
        if let Some((last, _)) = page.last() {
            let mut successor = last.key_bytes().to_vec();
            successor.push(0);
            cursor = EntityKey::new(
                transaction.tenant_id(),
                transaction.owner_user_id(),
                PROJECT_BRAIN_EVENT_INDEX_NAMESPACE,
                &successor,
            )?;
        }
        rows.extend(page.into_iter().map(|(key, _)| key));
        if exhausted || rows.len() > budget {
            break;
        }
    }
    let tombstone_bytes = rows
        .iter()
        .map(|key| crate::entity::overlay_write_bytes(key.encoded().len(), None))
        .sum::<usize>();
    if rows.len() > budget || tombstone_bytes > room {
        return database.entity_retire_range(transaction, start, end);
    }
    for key in rows {
        database.entity_delete(transaction, key)?;
    }
    Ok(())
}

fn drain_checkpointed_stream_prefix(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    retain_physical_sequence: u64,
) -> io::Result<()> {
    let key = stream_key(transaction, project_key)?;
    let _progress = database.stream_retire_prefix(transaction, &key, retain_physical_sequence)?;
    Ok(())
}

fn continue_checkpoint_retirement(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    projection: &Map<String, Value>,
) -> io::Result<()> {
    let checkpoint_sequence = projection
        .get("checkpointSequence")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Project Brain checkpoint sequence is malformed"))?;
    if checkpoint_sequence <= PROJECT_BRAIN_EVENT_CHECKPOINT_TAIL {
        return Ok(());
    }
    let retain_logical_sequence = checkpoint_sequence - PROJECT_BRAIN_EVENT_CHECKPOINT_TAIL + 1;
    let retain_key = event_index_key(transaction, project_key, retain_logical_sequence)?;
    let retained_position = match database.entity_get(transaction, &retain_key)? {
        Some(position) => position,
        None => {
            // Merged/relinked scopes (`relink_scope`) can jump `checkpointSequence`
            // over sparse logical sequence numbers so the exact `retain_logical_sequence`
            // key does not exist. Fall back to the earliest retained event index key
            // in `[retain_logical_sequence, checkpoint_sequence]` so physical stream
            // prefix retirement still completes safely instead of bricking recovery.
            let upper_logical = checkpoint_sequence.saturating_add(1);
            let upper_key = event_index_key(transaction, project_key, upper_logical)?;
            let page = database.entity_scan(transaction, &retain_key, &upper_key, 1)?;
            let Some((_, position)) = page.into_iter().next() else {
                return Ok(());
            };
            position
        }
    };
    if retained_position.len() != 16 {
        return Err(invalid_data("Project Brain event position is malformed"));
    }
    let retain_physical_sequence = read_u64_be(
        &retained_position,
        0,
        "Project Brain event position is malformed",
    )?;
    if retain_physical_sequence <= 1 {
        return Ok(());
    }
    drain_checkpointed_stream_prefix(database, transaction, project_key, retain_physical_sequence)
}

fn command_result(projection: &Map<String, Value>, event: Option<Value>) -> io::Result<Vec<u8>> {
    let head = projection
        .get("headSequence")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    serde_json::to_vec(&json!({
        "ok": true,
        "event": event,
        "projection": public_projection(projection)?,
        "pushHint": {"type": "project_brain_changed", "projectSequence": head},
    }))
    .map_err(|_| invalid_data("Project Brain command response cannot be encoded"))
}

pub(crate) fn get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
) -> io::Result<Vec<u8>> {
    let projection = load_projection(database, transaction, project_key)?;
    serde_json::to_vec(&public_projection(&projection)?)
        .map_err(|_| invalid_data("Project Brain projection response cannot be encoded"))
}

pub(crate) fn list_active(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<u8>> {
    let (mut cursor, end) = updated_index_range(transaction)?;
    let mut projects = Vec::new();
    let mut seen_projects = HashSet::new();
    loop {
        let rows = database.entity_scan(
            transaction,
            &cursor,
            &end,
            crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS,
        )?;
        if rows.is_empty() {
            break;
        }
        let mut successor = rows.last().expect("nonempty page").0.key_bytes().to_vec();
        successor.push(0);
        cursor = EntityKey::new(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            PROJECT_BRAIN_UPDATED_INDEX_NAMESPACE,
            &successor,
        )?;
        for (_, raw_project_key) in rows {
            let project_key = std::str::from_utf8(&raw_project_key)
                .map_err(|_| invalid_data("Project Brain updated index is malformed"))?;
            // Legacy update indexes may repeat projects across page boundaries.
            if !seen_projects.insert(project_key.to_owned()) {
                continue;
            }
            if recovery::can_skip(database, transaction, project_key)? {
                continue;
            }
            let projection = load_projection(database, transaction, project_key)?;
            let work_items = public_work_items(&projection, true)?;
            if !work_items.is_empty() {
                projects.push(json!({"projectKey":project_key,"workItems":work_items}));
            }
        }
    }
    serde_json::to_vec(&json!({"projects": projects}))
        .map_err(|_| invalid_data("Project Brain active-list response cannot be encoded"))
}

/// Storage-issued position after the last scanned project document; never an
/// offset. Documents are keyed by project digest, so settling or updating a
/// project never moves it across this position.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecoveryCursor {
    pub owner_user_id: u64,
    pub project_key: String,
}

impl RecoveryCursor {
    pub(crate) fn validate(&self, owner_user_id: u64) -> io::Result<()> {
        if self.owner_user_id != owner_user_id
            || self.project_key.is_empty()
            || self.project_key.chars().count() > 4096
        {
            return Err(invalid_input("Invalid Project Brain recovery cursor"));
        }
        Ok(())
    }
}

pub(crate) fn recovery_snapshot(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    cursor: Option<&RecoveryCursor>,
    include_cancelled: bool,
) -> io::Result<Vec<u8>> {
    // Yield a resumable prefix between projects. A legacy projection may be
    // large, so the row cap alone is not a useful request-latency bound.
    let started = std::time::Instant::now();
    recovery_snapshot_with_yield(database, transaction, cursor, include_cancelled, || {
        started.elapsed() >= std::time::Duration::from_secs(1)
    })
}

fn recovery_snapshot_with_yield(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    cursor: Option<&RecoveryCursor>,
    include_cancelled: bool,
    mut should_yield: impl FnMut() -> bool,
) -> io::Result<Vec<u8>> {
    // One document per project, never update-index rows: older generations
    // kept a row per historical save, which repeated legacy projects on every
    // page. Digest order is also unaffected by settlement or later updates,
    // so a complete walk visits each project exactly once.
    let (mut start, end) = document_range(transaction)?;
    if let Some(cursor) = cursor {
        cursor.validate(transaction.owner_user_id())?;
        // Advance past the exact key even if that project was since retired.
        start = document_key(transaction, &cursor.project_key)?
            .exact_range()?
            .1;
    }
    let rows = database.entity_scan(transaction, &start, &end, 1000)?;
    let mut projects = Vec::new();
    let mut consumed = 0;
    for (physical, document) in &rows {
        // Always consume one document, including an inactive one.
        // A short/empty active page must still advance its cursor.
        if consumed > 0 && should_yield() {
            break;
        }
        consumed += 1;
        let project_key = stored_project_key(transaction, physical, document)?;
        // The scanned envelope is the exact header its summary must match.
        // Active-work summaries say nothing about cancelled history.
        if !include_cancelled
            && recovery::proves_inactive(database, transaction, &project_key, document)?
        {
            continue;
        }
        let projection = load_projection(database, transaction, &project_key)?;
        let work_items = public_work_items(&projection, true)?;
        let cancelled = if include_cancelled {
            public_work_items(&projection, false)?
                .into_iter()
                .filter(|item| item.get("status").and_then(Value::as_str) == Some("cancelled"))
                .collect()
        } else {
            Vec::new()
        };
        if !work_items.is_empty() || !cancelled.is_empty() {
            let mut project = json!({
                "ownerUserId": transaction.owner_user_id(),
                "projectKey": project_key,
                "workItems": work_items,
            });
            if include_cancelled {
                project["cancelledWorkItems"] = Value::Array(cancelled);
            }
            projects.push(project);
        }
    }
    let capped = if consumed < rows.len() {
        true
    } else if rows.len() == 1000 {
        let after = rows
            .last()
            .expect("full page is nonempty")
            .0
            .clone()
            .exact_range()?
            .1;
        !database
            .entity_scan(transaction, &after, &end, 1)?
            .is_empty()
    } else {
        false
    };
    let mut result = json!({"projects": projects, "capped": capped});
    if include_cancelled {
        // An engine that ignores the request omits this; the caller then
        // never records its walk as complete.
        result["includesCancelled"] = Value::Bool(true);
    }
    if capped {
        let (physical, document) = &rows[consumed - 1];
        let cursor = RecoveryCursor {
            owner_user_id: transaction.owner_user_id(),
            project_key: stored_project_key(transaction, physical, document)?,
        };
        result["nextCursor"] = serde_json::to_value(cursor)
            .map_err(|_| invalid_data("Project Brain recovery cursor cannot be encoded"))?;
    }
    serde_json::to_vec(&result)
        .map_err(|_| invalid_data("Project Brain recovery snapshot cannot be encoded"))
}

pub(crate) fn rebuild(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    timestamp: u64,
) -> io::Result<Vec<u8>> {
    let key = stream_key(transaction, project_key)?;
    let physical_end = database.transaction_stream_next_sequence(transaction, &key)?;
    let checkpoint_document = versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &checkpoint_key(transaction, project_key)?,
        "project_brain_checkpoints",
        project_key,
        transaction.owner_user_id(),
        usize::MAX,
    )?;
    let (mut projection, mut physical_sequence, mut logical_sequence) =
        if let Some(raw_checkpoint) = checkpoint_document {
            let projection = serde_json::from_slice::<Value>(&raw_checkpoint)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .ok_or_else(|| invalid_data("Project Brain checkpoint is invalid"))?;
            let checkpoint_sequence = projection
                .get("checkpointSequence")
                .and_then(Value::as_u64)
                .filter(|sequence| {
                    projection.get("headSequence").and_then(Value::as_u64) == Some(*sequence)
                })
                .ok_or_else(|| invalid_data("Project Brain checkpoint sequence is invalid"))?;
            if projection.get("ownerUserId").and_then(Value::as_u64)
                != Some(transaction.owner_user_id())
                || projection.get("projectKey").and_then(Value::as_str) != Some(project_key)
            {
                return Err(invalid_data("Project Brain checkpoint ownership mismatch"));
            }
            let checkpoint_position = database
                .entity_get(
                    transaction,
                    &event_index_key(transaction, project_key, checkpoint_sequence)?,
                )?
                .ok_or_else(|| invalid_data("Project Brain checkpoint position is missing"))?;
            if checkpoint_position.len() != 16 {
                return Err(invalid_data(
                    "Project Brain checkpoint position is malformed",
                ));
            }
            let checkpoint_last = read_u64_be(
                &checkpoint_position,
                8,
                "Project Brain checkpoint position is malformed",
            )?;
            (
                projection,
                checkpoint_last
                    .checked_add(1)
                    .ok_or_else(|| invalid_data("Project Brain physical sequence overflow"))?,
                checkpoint_sequence
                    .checked_add(1)
                    .ok_or_else(|| invalid_data("Project Brain logical sequence overflow"))?,
            )
        } else {
            if physical_end == 1 {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Project Brain event stream not found",
                ));
            }
            (
                empty_projection(transaction.owner_user_id(), project_key),
                1,
                1,
            )
        };
    let mut replayed_events = 0_u64;
    while physical_sequence < physical_end {
        let (event, next_physical_sequence) =
            decode_event_chunks(database, transaction, &key, physical_sequence)?;
        if event.get("ownerUserId").and_then(Value::as_u64) != Some(transaction.owner_user_id())
            || event.get("projectKey").and_then(Value::as_str) != Some(project_key)
            || event.get("projectSequence").and_then(Value::as_u64) != Some(logical_sequence)
        {
            return Err(invalid_data("Project Brain event identity differs"));
        }
        fold_event(&mut projection, &event)?;
        physical_sequence = next_physical_sequence;
        logical_sequence = logical_sequence
            .checked_add(1)
            .ok_or_else(|| invalid_data("Project Brain logical sequence overflow"))?;
        replayed_events = replayed_events
            .checked_add(1)
            .ok_or_else(|| invalid_data("Project Brain replay count overflow"))?;
    }
    if physical_sequence != physical_end {
        return Err(invalid_data("Project Brain physical stream has a gap"));
    }
    save_projection(database, transaction, project_key, &projection, timestamp)?;
    serde_json::to_vec(&json!({
        "ok": true,
        "projectKey": project_key,
        "headSequence": projection["headSequence"],
        "checkpointSequence": projection["checkpointSequence"],
        "replayedEvents": replayed_events,
        "projection": public_projection(&projection)?,
    }))
    .map_err(|_| invalid_data("Project Brain rebuild response cannot be encoded"))
}

fn work_authoritative_key(item: &Map<String, Value>) -> (u64, u64, bool) {
    (
        item.get("finishedAt").and_then(Value::as_u64).unwrap_or(0),
        item.get("startedAt").and_then(Value::as_u64).unwrap_or(0),
        is_terminal_work_status(item.get("status").and_then(Value::as_str)),
    )
}

fn merge_relinked_immutable_rows<K: Clone + Eq + std::hash::Hash>(
    destination_rows: Option<&Value>,
    source_rows: Option<&Value>,
    identity: impl Fn(&Map<String, Value>) -> K,
    field: &str,
) -> io::Result<Vec<Value>> {
    let mut order: Vec<K> = Vec::new();
    let mut rows: HashMap<K, Map<String, Value>> = HashMap::new();
    for values in [destination_rows, source_rows].into_iter().flatten() {
        let Some(items) = values.as_array() else {
            continue;
        };
        for raw in items {
            let Some(item) = raw.as_object() else {
                continue;
            };
            let key = identity(item);
            match rows.get(&key) {
                Some(previous) if previous != item => {
                    return Err(conflict(&format!(
                        "Project Brain {field} identity conflict during relink"
                    )));
                }
                Some(_) => {}
                None => {
                    order.push(key.clone());
                    rows.insert(key, item.clone());
                }
            }
        }
    }
    Ok(order
        .into_iter()
        .map(|key| Value::Object(rows[&key].clone()))
        .collect())
}

fn merge_relinked_projections(
    owner_user_id: u64,
    project_key: &str,
    destination: &Map<String, Value>,
    source: &Map<String, Value>,
) -> io::Result<Map<String, Value>> {
    let mut merged = source.clone();
    for (key, value) in destination {
        merged.insert(key.clone(), value.clone());
    }
    merged.insert("version".to_owned(), Value::from(PROJECT_BRAIN_VERSION));
    merged.insert("ownerUserId".to_owned(), Value::from(owner_user_id));
    merged.insert("projectKey".to_owned(), Value::from(project_key));
    merged.insert("checkpointSequence".to_owned(), Value::from(0));

    let mut work_order: Vec<String> = Vec::new();
    let mut work_by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    for projection in [destination, source] {
        let Some(items) = projection.get("workItems").and_then(Value::as_array) else {
            continue;
        };
        for raw in items {
            let Some(item) = raw.as_object() else {
                continue;
            };
            let work_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if work_id.is_empty() {
                continue;
            }
            let Some(previous) = work_by_id.get(&work_id) else {
                work_order.push(work_id.clone());
                work_by_id.insert(work_id, item.clone());
                continue;
            };
            // Python max returns the first maximal candidate, so ties keep previous.
            let authoritative = if work_authoritative_key(item) > work_authoritative_key(previous) {
                item
            } else {
                previous
            };
            let mut combined = authoritative.clone();
            let mut changed_paths: Vec<Value> = Vec::new();
            for list in [previous.get("changedPaths"), item.get("changedPaths")]
                .into_iter()
                .flatten()
            {
                if let Some(values) = list.as_array() {
                    for value in values {
                        if !changed_paths.contains(value) {
                            changed_paths.push(value.clone());
                        }
                    }
                }
            }
            combined.insert("changedPaths".to_owned(), Value::Array(changed_paths));
            let mut artifact_order: Vec<String> = Vec::new();
            let mut artifacts_by_key: HashMap<String, Map<String, Value>> = HashMap::new();
            for list in [previous.get("artifacts"), item.get("artifacts")]
                .into_iter()
                .flatten()
            {
                if let Some(values) = list.as_array() {
                    for artifact in values {
                        let Some(artifact) = artifact.as_object() else {
                            continue;
                        };
                        let key = artifact
                            .get("id")
                            .and_then(Value::as_str)
                            .or_else(|| artifact.get("path").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_owned();
                        if key.is_empty() {
                            continue;
                        }
                        if !artifacts_by_key.contains_key(&key) {
                            artifact_order.push(key.clone());
                        }
                        artifacts_by_key.insert(key, artifact.clone());
                    }
                }
            }
            let artifact_values: Vec<Value> = artifact_order
                .iter()
                .map(|key| Value::Object(artifacts_by_key[key].clone()))
                .collect();
            combined.insert("artifacts".to_owned(), Value::Array(artifact_values));
            work_by_id.insert(work_id, combined);
        }
    }
    let work_values: Vec<Value> = work_order
        .iter()
        .map(|work_id| Value::Object(work_by_id[work_id].clone()))
        .collect();
    merged.insert(
        "workItems".to_owned(),
        Value::Array(ordered_work_items(&work_values)),
    );

    type NarrativeKey = (String, String, u64, String, String);
    let mut narrative_order: Vec<NarrativeKey> = Vec::new();
    let mut narratives: HashMap<NarrativeKey, Map<String, Value>> = HashMap::new();
    for projection in [destination, source] {
        let Some(items) = projection.get("narratives").and_then(Value::as_array) else {
            continue;
        };
        for raw in items {
            let Some(item) = raw.as_object() else {
                continue;
            };
            let key = (
                item.get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                item.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                item.get("timestamp").and_then(Value::as_u64).unwrap_or(0),
                item.get("workId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                item.get("conversationId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            );
            if !narratives.contains_key(&key) {
                narrative_order.push(key.clone());
            }
            narratives.insert(key, item.clone());
        }
    }
    let mut narrative_rows: Vec<Map<String, Value>> = narrative_order
        .iter()
        .map(|key| narratives[key].clone())
        .collect();
    narrative_rows.sort_by_key(|item| {
        (
            item.get("timestamp").and_then(Value::as_u64).unwrap_or(0),
            item.get("sequence").and_then(Value::as_u64).unwrap_or(0),
        )
    });
    let combined_head = (destination
        .get("headSequence")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + source
            .get("headSequence")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    .max(narrative_rows.len() as u64);
    let first_sequence = combined_head - narrative_rows.len() as u64 + 1;
    for (offset, item) in narrative_rows.iter_mut().enumerate() {
        item.insert(
            "sequence".to_owned(),
            Value::from(first_sequence + offset as u64),
        );
    }
    merged.insert(
        "narratives".to_owned(),
        Value::Array(narrative_rows.into_iter().map(Value::Object).collect()),
    );
    merged.insert("headSequence".to_owned(), Value::from(combined_head));

    merged.insert(
        "checkers".to_owned(),
        Value::Array(merge_relinked_immutable_rows(
            destination.get("checkers"),
            source.get("checkers"),
            |item| {
                (
                    item.get("checkerId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    item.get("version").and_then(Value::as_u64).unwrap_or(0),
                )
            },
            "checkers",
        )?),
    );
    let destination_charter = destination
        .get("charter")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let source_charter = source
        .get("charter")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let decisions = merge_relinked_immutable_rows(
        destination_charter.get("decisions"),
        source_charter.get("decisions"),
        |item| {
            item.get("decisionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        },
        "charter decisions",
    )?;
    let mut charter = source_charter;
    for (key, value) in destination_charter {
        charter.insert(key, value);
    }
    charter.insert("decisions".to_owned(), Value::Array(decisions));
    merged.insert("charter".to_owned(), Value::Object(charter));

    let mut watch_order: Vec<String> = Vec::new();
    let mut watch_by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    for projection in [destination, source] {
        let Some(items) = projection.get("watch").and_then(Value::as_array) else {
            continue;
        };
        for raw in items {
            let Some(item) = raw.as_object() else {
                continue;
            };
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let replace = match watch_by_id.get(&item_id) {
                None => true,
                Some(current) => {
                    item.get("updatedAt").and_then(Value::as_u64).unwrap_or(0)
                        >= current
                            .get("updatedAt")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                }
            };
            if replace {
                if !watch_by_id.contains_key(&item_id) {
                    watch_order.push(item_id.clone());
                }
                watch_by_id.insert(item_id, item.clone());
            }
        }
    }
    let mut watch_rows: Vec<Map<String, Value>> = watch_order
        .iter()
        .map(|item_id| watch_by_id[item_id].clone())
        .collect();
    watch_rows.sort_by_key(|item| item.get("updatedAt").and_then(Value::as_u64).unwrap_or(0));
    merged.insert(
        "watch".to_owned(),
        Value::Array(watch_rows.into_iter().map(Value::Object).collect()),
    );

    merged.insert("cursors".to_owned(), Value::Object(Map::new()));
    Ok(merged)
}

fn retire_scope_physical_state(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    updated_at: u64,
) -> io::Result<()> {
    let stream = stream_key(transaction, project_key)?;
    let physical_end = database.transaction_stream_next_sequence(transaction, &stream)?;
    if physical_end > 1 {
        database.stream_retire_prefix(transaction, &stream, physical_end)?;
    }
    let digest = project_digest(project_key);
    let (index_start, index_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PROJECT_BRAIN_EVENT_INDEX_NAMESPACE,
        &digest,
    )?;
    database.entity_retire_range(transaction, &index_start, &index_end)?;
    versioned_document::delete(
        database,
        transaction,
        document_key(transaction, project_key)?,
        LOGICAL_NAMESPACE,
        project_key,
        None,
    )?;
    recovery::remove_summary(database, transaction, project_key)?;
    let checkpoint_document_key = checkpoint_key(transaction, project_key)?;
    if database
        .entity_get(transaction, &checkpoint_document_key)?
        .is_some()
    {
        versioned_document::delete(
            database,
            transaction,
            checkpoint_document_key,
            "project_brain_checkpoints",
            project_key,
            None,
        )?;
    }
    database.entity_delete(
        transaction,
        updated_index_key(transaction, project_key, updated_at)?,
    )?;
    Ok(())
}

pub(crate) fn relink_scope(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    old_project_key: &str,
    new_project_key: &str,
    timestamp: u64,
) -> io::Result<bool> {
    let old_project_key = old_project_key.trim_end_matches(['/', '\\']);
    let new_project_key = new_project_key.trim_end_matches(['/', '\\']);
    if old_project_key == new_project_key {
        // Distinct raw paths can collapse to one brain identity after the
        // trailing-separator strip; the projection already lives at the
        // destination key, so there is nothing to move.
        return Ok(true);
    }
    let owner_user_id = transaction.owner_user_id();
    let old_document_key = document_key(transaction, old_project_key)?;
    let Some(old_raw) = versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &old_document_key,
        LOGICAL_NAMESPACE,
        old_project_key,
        owner_user_id,
        usize::MAX,
    )?
    else {
        return Ok(false);
    };
    let old_projection = parse_stored_projection(&old_raw, transaction, old_project_key)?;
    let old_updated = old_projection
        .get("_updatedAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Project Brain projection timestamp is missing"))?;

    let new_document_key = document_key(transaction, new_project_key)?;
    let destination_raw = versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &new_document_key,
        LOGICAL_NAMESPACE,
        new_project_key,
        owner_user_id,
        usize::MAX,
    )?;

    if let Some(destination_raw) = destination_raw {
        let destination = parse_stored_projection(&destination_raw, transaction, new_project_key)?;
        let destination_updated = destination
            .get("_updatedAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("Project Brain projection timestamp is missing"))?;
        let mut source = old_projection.clone();
        source.insert("projectKey".to_owned(), Value::from(new_project_key));
        let mut merged =
            merge_relinked_projections(owner_user_id, new_project_key, &destination, &source)?;
        let checkpoint_timestamp = old_updated.max(destination_updated).max(timestamp);
        let head = merged
            .get("headSequence")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("Project Brain head sequence is malformed"))?;
        let checkpoint_sequence = head
            .checked_add(1)
            .ok_or_else(|| invalid_data("Project Brain checkpoint sequence overflow"))?;
        merged.insert("headSequence".to_owned(), Value::from(checkpoint_sequence));
        merged.insert(
            "checkpointSequence".to_owned(),
            Value::from(checkpoint_sequence),
        );
        save_checkpoint(
            database,
            transaction,
            new_project_key,
            &merged,
            checkpoint_timestamp,
        )?;
        let snapshot_bytes = serde_json::to_vec(&Value::Object(merged.clone()))
            .map_err(|_| invalid_data("Project Brain checkpoint cannot be encoded"))?;
        let checkpoint_event = json!({
            "ownerUserId": owner_user_id,
            "projectKey": new_project_key,
            "projectSequence": checkpoint_sequence,
            "kind": "projection_checkpoint",
            "timestamp": checkpoint_timestamp,
            "payload": {
                "snapshotDigest": blake3::hash(&snapshot_bytes).to_hex().to_string(),
                "snapshotBytes": snapshot_bytes.len(),
            },
        });
        append_event(
            database,
            transaction,
            new_project_key,
            &checkpoint_event,
            checkpoint_sequence,
            checkpoint_timestamp,
        )?;
        if let Some(retain_logical_sequence) = checkpoint_sequence
            .checked_sub(PROJECT_BRAIN_EVENT_CHECKPOINT_TAIL)
            .and_then(|value| value.checked_add(1))
        {
            let digest = project_digest(new_project_key);
            let index_start = EntityKey::new(
                transaction.tenant_id(),
                owner_user_id,
                PROJECT_BRAIN_EVENT_INDEX_NAMESPACE,
                &digest,
            )?;
            let index_end = event_index_key(transaction, new_project_key, retain_logical_sequence)?;
            database.entity_retire_range(transaction, &index_start, &index_end)?;
        }
        save_projection(
            database,
            transaction,
            new_project_key,
            &merged,
            checkpoint_timestamp,
        )?;
        retire_scope_physical_state(database, transaction, old_project_key, old_updated)?;
        return Ok(true);
    }

    let old_stream = stream_key(transaction, old_project_key)?;
    let physical_end = database.transaction_stream_next_sequence(transaction, &old_stream)?;
    let old_digest = project_digest(old_project_key);
    let (index_start, index_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        owner_user_id,
        PROJECT_BRAIN_EVENT_INDEX_NAMESPACE,
        &old_digest,
    )?;
    let mut moved_events: Vec<(u64, Value)> = Vec::new();
    let first_index = database.entity_scan(transaction, &index_start, &index_end, 1)?;
    if let Some((_, position)) = first_index.first() {
        if position.len() != 16 {
            return Err(invalid_data("Project Brain event position is malformed"));
        }
        let mut physical_sequence =
            read_u64_be(position, 0, "Project Brain event position is malformed")?;
        while physical_sequence < physical_end {
            let (event, next_physical_sequence) =
                decode_event_chunks(database, transaction, &old_stream, physical_sequence)?;
            if event.get("ownerUserId").and_then(Value::as_u64) != Some(owner_user_id)
                || event.get("projectKey").and_then(Value::as_str) != Some(old_project_key)
            {
                return Err(invalid_data("Project Brain event identity differs"));
            }
            let logical_sequence = event
                .get("projectSequence")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid_data("Project Brain event sequence is malformed"))?;
            let mut moved = event
                .as_object()
                .cloned()
                .ok_or_else(|| invalid_data("Project Brain event is invalid"))?;
            moved.insert("projectKey".to_owned(), Value::from(new_project_key));
            moved_events.push((logical_sequence, Value::Object(moved)));
            physical_sequence = next_physical_sequence;
        }
        if physical_sequence != physical_end {
            return Err(invalid_data("Project Brain physical stream has a gap"));
        }
    }
    for (logical_sequence, event) in &moved_events {
        let event_timestamp = event
            .get("timestamp")
            .and_then(Value::as_u64)
            .unwrap_or(timestamp);
        append_event(
            database,
            transaction,
            new_project_key,
            event,
            *logical_sequence,
            event_timestamp,
        )?;
    }
    let old_checkpoint_key = checkpoint_key(transaction, old_project_key)?;
    let old_checkpoint = versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &old_checkpoint_key,
        "project_brain_checkpoints",
        old_project_key,
        owner_user_id,
        usize::MAX,
    )?;
    if let Some(raw_checkpoint) = old_checkpoint {
        let mut checkpoint = serde_json::from_slice::<Value>(&raw_checkpoint)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("Project Brain checkpoint is invalid"))?;
        if checkpoint.get("ownerUserId").and_then(Value::as_u64) != Some(owner_user_id)
            || checkpoint.get("projectKey").and_then(Value::as_str) != Some(old_project_key)
        {
            return Err(invalid_data("Project Brain checkpoint ownership mismatch"));
        }
        checkpoint.insert("projectKey".to_owned(), Value::from(new_project_key));
        save_checkpoint(
            database,
            transaction,
            new_project_key,
            &checkpoint,
            timestamp,
        )?;
    }
    retire_scope_physical_state(database, transaction, old_project_key, old_updated)?;
    let mut document = old_projection;
    document.insert("projectKey".to_owned(), Value::from(new_project_key));
    save_projection(
        database,
        transaction,
        new_project_key,
        &document,
        old_updated,
    )?;
    Ok(true)
}

fn cursor_prepare(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CommandRequest,
) -> io::Result<Vec<u8>> {
    let conversation_id = required_text(&request.payload, "conversation_id", 256)?;
    let mut projection = load_projection(database, transaction, &request.project_key)?;
    if projection["cursors"].get(conversation_id).is_none() {
        let sequence = projection["headSequence"]
            .as_u64()
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| invalid_data("Project Brain sequence overflow"))?;
        let event = json!({
            "ownerUserId": transaction.owner_user_id(),
            "projectKey": request.project_key,
            "projectSequence": sequence,
            "kind": "cursor_initialized",
            "timestamp": request.timestamp,
            "payload": {
                "conversationId": conversation_id,
                "deliveredSequence": sequence,
            },
        });
        fold_event(&mut projection, &event)?;
        append_event(
            database,
            transaction,
            &request.project_key,
            &event,
            sequence,
            request.timestamp,
        )?;
        install_checkpoint_if_due(
            database,
            transaction,
            &request.project_key,
            &mut projection,
            request.timestamp,
        )?;
        continue_checkpoint_retirement(database, transaction, &request.project_key, &projection)?;
        save_projection(
            database,
            transaction,
            &request.project_key,
            &projection,
            request.timestamp,
        )?;
        return serde_json::to_vec(&json!({
            "initialized": true,
            "entries": [],
            "fromSequence": sequence,
            "toSequence": sequence,
            "headSequence": sequence,
            "deliveryToken": "",
        }))
        .map_err(|_| invalid_data("Project Brain cursor response cannot be encoded"));
    }

    let delivered = projection["cursors"][conversation_id]["deliveredSequence"]
        .as_u64()
        .unwrap_or(0);
    let limit = match request.payload.get("limit") {
        None => 12,
        Some(_) => required_u64(&request.payload, "limit", 1, 12)? as usize,
    };
    let token_budget = match request.payload.get("token_budget") {
        None => 900,
        Some(_) => required_u64(&request.payload, "token_budget", 1, 900)? as usize,
    };
    let mut entries = Vec::new();
    let mut spent = 0_usize;
    let narratives = projection
        .get("narratives")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_data("Project Brain narratives are malformed"))?;
    for item in narratives {
        let sequence = item.get("sequence").and_then(Value::as_u64).unwrap_or(0);
        if sequence <= delivered {
            continue;
        }
        let cost = item
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .len()
            .max(1)
            + 12;
        if !entries.is_empty() && spent + cost > token_budget {
            break;
        }
        if entries.is_empty() && cost > token_budget {
            return Err(invalid_data(
                "Stored Project narrative exceeds the delivery budget",
            ));
        }
        entries.push(item.clone());
        spent += cost;
        if entries.len() >= limit {
            break;
        }
    }
    let to_sequence = entries
        .last()
        .and_then(|item| item.get("sequence"))
        .and_then(Value::as_u64)
        .unwrap_or(delivered);
    let delivery_token = if entries.is_empty() {
        String::new()
    } else {
        format!(
            "{:x}",
            Sha256::digest(
                format!(
                    "{}\0{}\0{}\0{}\0{}",
                    transaction.owner_user_id(),
                    request.project_key,
                    conversation_id,
                    delivered,
                    to_sequence
                )
                .as_bytes()
            )
        )
    };
    serde_json::to_vec(&json!({
        "initialized": false,
        "entries": entries,
        "fromSequence": delivered,
        "toSequence": to_sequence,
        "headSequence": projection["headSequence"],
        "deliveryToken": delivery_token,
    }))
    .map_err(|_| invalid_data("Project Brain cursor response cannot be encoded"))
}

pub(crate) fn command(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CommandRequest,
) -> io::Result<Vec<u8>> {
    if request.action == CommandAction::CursorPrepare {
        return cursor_prepare(database, transaction, request);
    }
    let mut projection = load_projection(database, transaction, &request.project_key)?;
    let current_head = projection
        .get("headSequence")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Project Brain head sequence is malformed"))?;
    let (kind, event_payload) = match request.action {
        CommandAction::WorkStart => {
            let work_item = request
                .payload
                .get("work_item")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_input("work_item must be an object"))?;
            let validated = validated_work_item(work_item)?;
            let work_id = validated
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_input("work_item id is missing"))?;
            if let Some(index) = work_index(&projection, work_id) {
                let existing = &projection["workItems"][index];
                if existing.get("taskId") != validated.get("taskId")
                    || existing.get("conversationId") != validated.get("conversationId")
                {
                    return Err(conflict("Project work ownership is immutable"));
                }
                return command_result(&projection, None);
            }
            ("work_started", json!({"workItem": validated}))
        }
        CommandAction::WorkRefine => {
            let work_id = required_text(&request.payload, "work_id", 128)?;
            let index = work_index(&projection, work_id).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "Project work item not found")
            })?;
            let item = &projection["workItems"][index];
            let title = required_text(&request.payload, "title", 500)?.trim();
            let priority = required_u64(&request.payload, "title_priority", 1, 1000)?;
            if item.get("status").and_then(Value::as_str) != Some("active")
                || item.get("_titleRefined").and_then(Value::as_bool) == Some(true)
                || priority
                    <= item
                        .get("_titlePriority")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
            {
                return command_result(&projection, None);
            }
            (
                "work_title_refined",
                json!({"workId": work_id, "title": title, "titlePriority": priority}),
            )
        }
        CommandAction::WorkChange => {
            let work_id = required_text(&request.payload, "work_id", 128)?;
            if work_index(&projection, work_id).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Project work item not found",
                ));
            }
            let changed_paths = match request.payload.get("changed_paths") {
                Some(value) => string_list(Some(value), usize::MAX, 4096)?,
                None => Vec::new(),
            };
            let changed_artifacts = match request.payload.get("artifacts") {
                Some(value) => artifacts(Some(value))?,
                None => Vec::new(),
            };
            (
                "work_changed",
                json!({
                    "workId": work_id,
                    "changedPaths": changed_paths,
                    "artifacts": changed_artifacts,
                }),
            )
        }
        CommandAction::WorkFinish => {
            let work_id = required_text(&request.payload, "work_id", 128)?;
            let index = work_index(&projection, work_id).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "Project work item not found")
            })?;
            let current = projection["workItems"][index]
                .get("status")
                .and_then(Value::as_str);
            let status = required_text(&request.payload, "status", 32)?;
            if !is_terminal_work_status(Some(status)) {
                return Err(invalid_input("Invalid Project work terminal status"));
            }
            if is_terminal_work_status(current) && !interruption_supersedes(current, status) {
                return command_result(&projection, None);
            }
            let result_summary = request
                .payload
                .get("result_summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(4000)
                .collect::<String>();
            (
                "work_finished",
                json!({"workId": work_id, "status": status, "resultSummary": result_summary}),
            )
        }
        CommandAction::NarrativeAdd => {
            let text = required_text(&request.payload, "text", 720)?;
            let kind = required_text(&request.payload, "kind", 64)?;
            let work_id = request
                .payload
                .get("work_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(128)
                .collect::<String>();
            let conversation_id = request
                .payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(256)
                .collect::<String>();
            (
                "narrative_added",
                json!({
                    "narrativeKind": kind,
                    "text": bounded_utf8(text, MAX_PROJECT_BRAIN_NARRATIVE_TEXT_BYTES),
                    "workId": work_id,
                    "conversationId": conversation_id,
                }),
            )
        }
        CommandAction::CheckerRegister => {
            let definition = request
                .payload
                .get("definition")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_input("Checker definition must be an object"))?;
            let validated = validated_checker(definition)?;
            let checker_id = validated
                .get("checkerId")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_input("Checker id is missing"))?;
            let version = validated
                .get("version")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid_input("Checker version is missing"))?;
            let checkers = projection
                .get("checkers")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid_data("Project Brain checkers are malformed"))?;
            if let Some(existing) = checkers.iter().find(|item| {
                item.get("checkerId").and_then(Value::as_str) == Some(checker_id)
                    && item.get("version").and_then(Value::as_u64) == Some(version)
            }) {
                if existing != &validated {
                    return Err(conflict("Checker versions are immutable"));
                }
                return command_result(&projection, None);
            }
            ("checker_registered", json!({"definition": validated}))
        }
        CommandAction::DecisionPromote => {
            let decision = request
                .payload
                .get("decision")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_input("Decision must be an object"))?;
            let checker_ref = decision
                .get("checkerRef")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_input("Decision checkerRef is required"))?;
            let checker_id = required_text(checker_ref, "id", 128)?;
            let version = required_u64(checker_ref, "version", 1, u64::MAX)?;
            if !checker_exists(&projection, checker_id, version) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Decision references an unknown checker version",
                ));
            }
            let decision_id = required_text(decision, "decisionId", 128)?;
            required_text(decision, "text", 4000)?;
            required_text(decision, "sourceConversationId", 256)?;
            required_text(decision, "sourceTurnId", 256)?;
            if !matches!(
                decision.get("latestVerification"),
                Some(Value::Null | Value::Object(_))
            ) {
                return Err(invalid_input(
                    "Decision latestVerification must be null or an object",
                ));
            }
            let decisions = projection
                .get("charter")
                .and_then(|charter| charter.get("decisions"))
                .and_then(Value::as_array)
                .ok_or_else(|| invalid_data("Project Brain charter decisions are malformed"))?;
            if let Some(existing) = decisions
                .iter()
                .find(|item| item.get("decisionId").and_then(Value::as_str) == Some(decision_id))
            {
                if existing != &Value::Object(decision.clone()) {
                    return Err(conflict("Charter decisions are immutable"));
                }
                return command_result(&projection, None);
            }
            (
                "decision_promoted",
                json!({"decision": Value::Object(decision.clone())}),
            )
        }
        CommandAction::CheckerResult => {
            let result = request
                .payload
                .get("result")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_input("Checker result must be an object"))?;
            let checker_ref = result
                .get("checkerRef")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_input("Checker result ref is required"))?;
            let checker_id = required_text(checker_ref, "id", 128)?;
            let version = required_u64(checker_ref, "version", 1, u64::MAX)?;
            if !checker_exists(&projection, checker_id, version) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Checker result version is not registered",
                ));
            }
            let ok = result
                .get("ok")
                .and_then(Value::as_bool)
                .ok_or_else(|| invalid_input("Invalid Checker result"))?;
            let timed_out = result
                .get("timedOut")
                .and_then(Value::as_bool)
                .ok_or_else(|| invalid_input("Invalid Checker result"))?;
            let summary = result.get("summary").and_then(Value::as_str).unwrap_or("");
            let output = result.get("output").and_then(Value::as_str).unwrap_or("");
            if summary.chars().count() > 1000 || output.chars().count() > 4000 {
                return Err(invalid_input("Invalid Checker result"));
            }
            let exit_code = match result.get("exitCode") {
                None | Some(Value::Null) => Value::Null,
                Some(Value::Number(value)) if value.as_i64().is_some() => {
                    Value::Number(value.clone())
                }
                Some(_) => return Err(invalid_input("Invalid Checker exitCode")),
            };
            let work_id = result
                .get("workId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(128)
                .collect::<String>();
            let decision_id = request
                .payload
                .get("decision_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(128)
                .collect::<String>();
            (
                "checker_result",
                json!({
                    "result": {
                        "checkerRef": {"id": checker_id, "version": version},
                        "label": required_text(result, "label", 256)?,
                        "ok": ok,
                        "exitCode": exit_code,
                        "timedOut": timed_out,
                        "durationMs": required_u64(result, "durationMs", 0, u64::MAX)?,
                        "reason": required_text(result, "reason", 64)?,
                        "summary": summary,
                        "output": output,
                        "workId": work_id,
                        "timestamp": required_u64(result, "timestamp", 0, u64::MAX)?,
                    },
                    "decisionId": decision_id,
                }),
            )
        }
        CommandAction::WatchAdd | CommandAction::WatchUpdate => {
            let item = request
                .payload
                .get("item")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_input("Watch item must be an object"))?;
            let validated = validated_watch_item(item)?;
            let item_id = validated
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_input("Watch item id is missing"))?;
            let existing = watch_index(&projection, item_id);
            if request.action == CommandAction::WatchAdd {
                if let Some(index) = existing {
                    if projection["watch"][index] != validated {
                        return Err(conflict("Project Watch item already exists"));
                    }
                    return command_result(&projection, None);
                }
                ("watch_added", json!({"item": validated}))
            } else {
                if existing.is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "Project Watch item not found",
                    ));
                }
                ("watch_updated", json!({"item": validated}))
            }
        }
        CommandAction::WatchDelete => {
            let item_id = required_text(&request.payload, "item_id", 128)?;
            if watch_index(&projection, item_id).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Project Watch item not found",
                ));
            }
            ("watch_deleted", json!({"itemId": item_id}))
        }
        CommandAction::CursorConfirm => {
            let conversation_id = required_text(&request.payload, "conversation_id", 256)?;
            let delivered = required_u64(&request.payload, "delivered_sequence", 0, u64::MAX)?;
            let from_sequence = required_u64(&request.payload, "from_sequence", 0, u64::MAX)?;
            let expected = format!(
                "{:x}",
                Sha256::digest(
                    format!(
                        "{}\0{}\0{}\0{}\0{}",
                        transaction.owner_user_id(),
                        request.project_key,
                        conversation_id,
                        from_sequence,
                        delivered
                    )
                    .as_bytes()
                )
            );
            if request
                .payload
                .get("delivery_token")
                .and_then(Value::as_str)
                != Some(&expected)
            {
                return Err(invalid_input("Invalid narrative delivery token"));
            }
            let current = projection["cursors"]
                .get(conversation_id)
                .and_then(|value| value.get("deliveredSequence"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if delivered <= current {
                return command_result(&projection, None);
            }
            (
                "cursor_confirmed",
                json!({
                    "conversationId": conversation_id,
                    "deliveredSequence": delivered.min(current_head),
                }),
            )
        }
        CommandAction::CursorPrepare => {
            return Err(invalid_data(
                "cursor prepare must return before event transition",
            ));
        }
    };
    let sequence = current_head
        .checked_add(1)
        .ok_or_else(|| invalid_data("Project Brain sequence overflow"))?;
    let event = json!({
        "ownerUserId": transaction.owner_user_id(),
        "projectKey": request.project_key,
        "projectSequence": sequence,
        "kind": kind,
        "timestamp": request.timestamp,
        "payload": event_payload,
    });
    fold_event(&mut projection, &event)?;
    append_event(
        database,
        transaction,
        &request.project_key,
        &event,
        sequence,
        request.timestamp,
    )?;
    install_checkpoint_if_due(
        database,
        transaction,
        &request.project_key,
        &mut projection,
        request.timestamp,
    )?;
    continue_checkpoint_retirement(database, transaction, &request.project_key, &projection)?;
    save_projection(
        database,
        transaction,
        &request.project_key,
        &projection,
        request.timestamp,
    )?;
    command_result(&projection, Some(event))
}

fn fold_event(projection: &mut Map<String, Value>, event: &Value) -> io::Result<()> {
    let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
    let payload = event
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_data("Project Brain event payload is malformed"))?;
    let sequence = event
        .get("projectSequence")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Project Brain event sequence is malformed"))?;
    let timestamp = event.get("timestamp").and_then(Value::as_u64).unwrap_or(0);
    match kind {
        "work_started" => {
            let item = payload
                .get("workItem")
                .cloned()
                .ok_or_else(|| invalid_data("Project Brain work event is malformed"))?;
            let work_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            if work_index(projection, work_id).is_none() {
                let items = projection
                    .get_mut("workItems")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| invalid_data("Project Brain work items are malformed"))?;
                items.push(item);
                *items = ordered_work_items(items);
            }
        }
        "work_title_refined" => {
            let work_id = payload.get("workId").and_then(Value::as_str).unwrap_or("");
            if let Some(index) = work_index(projection, work_id) {
                let item = projection
                    .get_mut("workItems")
                    .and_then(Value::as_array_mut)
                    .and_then(|items| items.get_mut(index))
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| invalid_data("Project Brain work item is malformed"))?;
                let priority = payload
                    .get("titlePriority")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if item.get("status").and_then(Value::as_str) == Some("active")
                    && item.get("_titleRefined").and_then(Value::as_bool) != Some(true)
                    && priority
                        > item
                            .get("_titlePriority")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                {
                    item.insert("title".to_owned(), payload["title"].clone());
                    item.insert("_titlePriority".to_owned(), Value::from(priority));
                    item.insert("_titleRefined".to_owned(), Value::Bool(true));
                }
            }
        }
        "work_changed" => {
            let work_id = payload.get("workId").and_then(Value::as_str).unwrap_or("");
            if let Some(index) = work_index(projection, work_id) {
                let item = projection
                    .get_mut("workItems")
                    .and_then(Value::as_array_mut)
                    .and_then(|items| items.get_mut(index))
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| invalid_data("Project Brain work item is malformed"))?;
                if item.get("status").and_then(Value::as_str) == Some("active") {
                    let mut paths = item
                        .get("changedPaths")
                        .and_then(Value::as_array)
                        .ok_or_else(|| invalid_data("Project Brain changedPaths is malformed"))?
                        .clone();
                    let payload_paths = payload
                        .get("changedPaths")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            invalid_data("Project Brain event changedPaths is malformed")
                        })?;
                    for path in payload_paths {
                        let normalized = path.as_str().unwrap_or("").trim();
                        if !normalized.is_empty()
                            && !paths.iter().any(|path| path.as_str() == Some(normalized))
                        {
                            paths.push(Value::String(normalized.to_owned()));
                        }
                    }
                    item.insert("changedPaths".to_owned(), Value::Array(paths));
                    let mut merged = item
                        .get("artifacts")
                        .and_then(Value::as_array)
                        .ok_or_else(|| invalid_data("Project Brain artifacts is malformed"))?
                        .clone();
                    let payload_artifacts = payload
                        .get("artifacts")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            invalid_data("Project Brain event artifacts is malformed")
                        })?;
                    for artifact in payload_artifacts {
                        let identity = artifact
                            .get("id")
                            .or_else(|| artifact.get("path"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if identity.is_empty() {
                            continue;
                        }
                        if let Some(existing) = merged.iter().position(|candidate| {
                            candidate
                                .get("id")
                                .or_else(|| candidate.get("path"))
                                .and_then(Value::as_str)
                                == Some(identity)
                        }) {
                            merged.remove(existing);
                        }
                        merged.push(artifact.clone());
                    }
                    item.insert("artifacts".to_owned(), Value::Array(merged));
                }
            }
        }
        "work_finished" => {
            let work_id = payload.get("workId").and_then(Value::as_str).unwrap_or("");
            if let Some(index) = work_index(projection, work_id) {
                let (has_output, status, summary, title, conversation_id) = {
                    let item = projection
                        .get_mut("workItems")
                        .and_then(Value::as_array_mut)
                        .and_then(|items| items.get_mut(index))
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| invalid_data("Project Brain work item is malformed"))?;
                    let current = item.get("status").and_then(Value::as_str);
                    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
                    if interruption_supersedes(current, status) {
                        // The cancelled row's work_result narrative already
                        // exists and renders the corrected status.
                        item.insert("status".to_owned(), payload["status"].clone());
                        projection.insert("headSequence".to_owned(), Value::from(sequence));
                        return Ok(());
                    }
                    if current != Some("active") {
                        projection.insert("headSequence".to_owned(), Value::from(sequence));
                        return Ok(());
                    }
                    item.insert("status".to_owned(), payload["status"].clone());
                    item.insert(
                        "resultSummary".to_owned(),
                        Value::String(
                            payload["resultSummary"]
                                .as_str()
                                .unwrap_or("")
                                .trim()
                                .chars()
                                .take(4000)
                                .collect(),
                        ),
                    );
                    item.insert("finishedAt".to_owned(), Value::from(timestamp));
                    (
                        item["changedPaths"]
                            .as_array()
                            .is_some_and(|value| !value.is_empty())
                            || item["artifacts"]
                                .as_array()
                                .is_some_and(|value| !value.is_empty()),
                        item["status"].as_str().unwrap_or("").to_owned(),
                        item["resultSummary"].as_str().unwrap_or("").to_owned(),
                        item["title"].as_str().unwrap_or("").to_owned(),
                        item["conversationId"].as_str().unwrap_or("").to_owned(),
                    )
                };
                let work_items = projection
                    .get("workItems")
                    .and_then(Value::as_array)
                    .ok_or_else(|| invalid_data("Project Brain work items are malformed"))?;
                let ordered = ordered_work_items(work_items);
                projection.insert("workItems".to_owned(), Value::Array(ordered));
                if has_output || matches!(status.as_str(), "failed" | "cancelled" | "interrupted") {
                    let narrative = if summary.is_empty() {
                        format!(
                            "{}: {status}",
                            if title.is_empty() { work_id } else { &title }
                        )
                    } else {
                        summary
                    };
                    append_narrative(
                        projection,
                        sequence,
                        "work_result",
                        &narrative,
                        timestamp,
                        work_id,
                        &conversation_id,
                    )?;
                }
            }
        }
        "narrative_added" => append_narrative(
            projection,
            sequence,
            payload
                .get("narrativeKind")
                .and_then(Value::as_str)
                .unwrap_or("note"),
            payload.get("text").and_then(Value::as_str).unwrap_or(""),
            timestamp,
            payload.get("workId").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )?,
        "checker_registered" => {
            let definition = payload
                .get("definition")
                .cloned()
                .ok_or_else(|| invalid_data("Project Brain checker event is malformed"))?;
            let checker_id = definition
                .get("checkerId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = definition
                .get("version")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if !checker_exists(projection, checker_id, version) {
                projection["checkers"]
                    .as_array_mut()
                    .ok_or_else(|| invalid_data("Project Brain checkers are malformed"))?
                    .push(definition);
            }
        }
        "decision_promoted" => {
            let decision = payload
                .get("decision")
                .cloned()
                .ok_or_else(|| invalid_data("Project Brain decision event is malformed"))?;
            let decision_id = decision
                .get("decisionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let decisions = projection["charter"]["decisions"]
                .as_array_mut()
                .ok_or_else(|| invalid_data("Project Brain charter is malformed"))?;
            if !decisions
                .iter()
                .any(|item| item.get("decisionId").and_then(Value::as_str) == Some(decision_id))
            {
                decisions.push(decision.clone());
            }
            append_narrative(
                projection,
                sequence,
                "decision",
                decision.get("text").and_then(Value::as_str).unwrap_or(""),
                timestamp,
                "",
                decision
                    .get("sourceConversationId")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )?;
        }
        "checker_result" => {
            let result = payload
                .get("result")
                .cloned()
                .ok_or_else(|| invalid_data("Project Brain checker result is malformed"))?;
            let result_ref = &result["checkerRef"];
            let decision_id = payload
                .get("decisionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            for decision in projection["charter"]["decisions"]
                .as_array_mut()
                .ok_or_else(|| invalid_data("Project Brain charter is malformed"))?
            {
                let decision_ref = &decision["checkerRef"];
                let same_checker = decision_ref.get("id") == result_ref.get("id")
                    && decision_ref.get("version") == result_ref.get("version");
                if same_checker
                    && (decision_id.is_empty()
                        || decision.get("decisionId").and_then(Value::as_str) == Some(decision_id))
                {
                    decision["latestVerification"] = result.clone();
                }
            }
            if result.get("ok").and_then(Value::as_bool) != Some(true) {
                let checker_id = result_ref.get("id").and_then(Value::as_str).unwrap_or("");
                let label = result
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .or((!checker_id.is_empty()).then_some(checker_id))
                    .unwrap_or("Checker");
                let reason = result
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("checker failed");
                append_narrative(
                    projection,
                    sequence,
                    "checker_failed",
                    &format!("{label}: {reason}"),
                    timestamp,
                    result.get("workId").and_then(Value::as_str).unwrap_or(""),
                    "",
                )?;
            }
        }
        "watch_added" | "watch_updated" | "watch_deleted" => {
            let item = payload.get("item").cloned().unwrap_or_else(|| json!({}));
            let item_id = item
                .get("id")
                .or_else(|| payload.get("itemId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let watch = projection["watch"]
                .as_array_mut()
                .ok_or_else(|| invalid_data("Project Brain watch is malformed"))?;
            let previous = watch
                .iter()
                .find(|row| row.get("id").and_then(Value::as_str) == Some(item_id))
                .cloned()
                .unwrap_or_else(|| json!({}));
            watch.retain(|row| row.get("id").and_then(Value::as_str) != Some(item_id));
            let (narrative, source_conversation) = if kind == "watch_deleted" {
                (
                    format!(
                        "Watch removed: {}",
                        previous
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .unwrap_or(item_id)
                    ),
                    previous
                        .get("sourceConversationId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                )
            } else {
                watch.push(item.clone());
                let action = if item.get("status").and_then(Value::as_str) == Some("resolved") {
                    "resolved"
                } else if kind == "watch_added" {
                    "added"
                } else {
                    "updated"
                };
                (
                    format!(
                        "Watch {action}: {}",
                        item.get("text")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .unwrap_or(item_id)
                    ),
                    item.get("sourceConversationId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                )
            };
            append_narrative(
                projection,
                sequence,
                kind,
                &narrative,
                timestamp,
                "",
                &source_conversation,
            )?;
        }
        "cursor_initialized" | "cursor_confirmed" => {
            let conversation_id = payload
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !conversation_id.is_empty() {
                let requested = payload
                    .get("deliveredSequence")
                    .and_then(Value::as_u64)
                    .unwrap_or(sequence);
                let cursors = projection["cursors"]
                    .as_object_mut()
                    .ok_or_else(|| invalid_data("Project Brain cursors are malformed"))?;
                let current = cursors
                    .get(conversation_id)
                    .and_then(|value| value.get("deliveredSequence"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                cursors.insert(
                    conversation_id.to_owned(),
                    json!({"deliveredSequence": current.max(requested), "updatedAt": timestamp}),
                );
            }
        }
        _ => return Err(invalid_data("Unsupported Project Brain event kind")),
    }
    projection.insert("headSequence".to_owned(), Value::from(sequence));
    projection.insert("_updatedAt".to_owned(), Value::from(timestamp));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(first: u64, last: u64) -> Vec<u8> {
        [first.to_be_bytes(), last.to_be_bytes()].concat()
    }

    #[test]
    fn event_payloads_are_chunked_and_indexed_at_physical_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        let event = json!({"payload": "x".repeat(EVENT_CHUNK_BYTES + 1)});

        assert_eq!(
            append_event(&database, &mut transaction, "/chunked", &event, 1, 5).unwrap(),
            (1, 2)
        );
        let chunked_index = event_index_key(&transaction, "/chunked", 1).unwrap();
        assert_eq!(
            database
                .entity_get(&mut transaction, &chunked_index)
                .unwrap(),
            Some(position(1, 2))
        );
        database.commit(transaction).unwrap();

        let key = StreamKey::new(7, 11, STREAM_DOMAIN, &project_digest("/chunked")).unwrap();
        let page = database.stream_read(7, 11, &key, 1, 3).unwrap();
        assert_eq!(page.events.len(), 2);
        assert_eq!(&page.events[0].event.payload[..8], EVENT_CHUNK_MAGIC);
        assert_eq!(&page.events[1].event.payload[..8], EVENT_CHUNK_MAGIC);
    }

    #[test]
    fn rebuild_restores_projection_from_the_semantic_event_stream() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let project_key = "/rebuild";
        for (timestamp, text) in [(1, "first"), (2, "second")] {
            let mut transaction = database.begin(7, 11).unwrap();
            command(
                &database,
                &mut transaction,
                &CommandRequest {
                    project_key: project_key.to_owned(),
                    action: CommandAction::NarrativeAdd,
                    payload: json!({"text": text, "kind": "note"})
                        .as_object()
                        .unwrap()
                        .clone(),
                    timestamp,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }

        let mut remove_projection = database.begin(7, 11).unwrap();
        let projection_key = document_key(&remove_projection, project_key).unwrap();
        database
            .entity_delete(&mut remove_projection, projection_key)
            .unwrap();
        database.commit(remove_projection).unwrap();

        let mut transaction = database.begin(7, 11).unwrap();
        let rebuilt = rebuild(&database, &mut transaction, project_key, 3).unwrap();
        let rebuilt: Value = serde_json::from_slice(&rebuilt).unwrap();
        assert_eq!(rebuilt["headSequence"], 2);
        assert_eq!(rebuilt["checkpointSequence"], 0);
        assert_eq!(rebuilt["replayedEvents"], 2);
        assert_eq!(rebuilt["projection"]["narratives"][0]["text"], "first");
        assert_eq!(rebuilt["projection"]["narratives"][1]["text"], "second");
        database.commit(transaction).unwrap();

        let mut inspect = database.begin(7, 11).unwrap();
        let stored: Value =
            serde_json::from_slice(&get(&database, &mut inspect, project_key).unwrap()).unwrap();
        assert_eq!(stored, rebuilt["projection"]);
    }

    #[test]
    fn recovery_snapshot_yields_after_inactive_rows_without_skipping_active_work() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        for (project, timestamp, active) in [
            ("/inactive", 30, false),
            ("/second", 20, true),
            ("/last", 10, true),
        ] {
            let mut seed = database.begin(7, 11).unwrap();
            let mut projection = empty_projection(11, project);
            if active {
                projection.insert(
                    "workItems".into(),
                    json!([
                        {"id": project, "taskId": project, "status": "active"}
                    ]),
                );
            }
            save_projection(&database, &mut seed, project, &projection, timestamp).unwrap();
            database.commit(seed).unwrap();
        }
        let mut cursor = None;
        let mut seen = Vec::new();
        for page_number in 0..3 {
            let mut tx = database.begin(7, 11).unwrap();
            let page: Value = serde_json::from_slice(
                &recovery_snapshot_with_yield(&database, &mut tx, cursor.as_ref(), false, || true)
                    .unwrap(),
            )
            .unwrap();
            let projects = page["projects"].as_array().unwrap();
            assert!(
                projects.len() <= 1,
                "each yielded page consumes one project"
            );
            seen.extend(
                projects
                    .iter()
                    .map(|p| p["projectKey"].as_str().unwrap().to_owned()),
            );
            assert_eq!(page["capped"], page_number < 2);
            cursor = page
                .get("nextCursor")
                .cloned()
                .map(|c| serde_json::from_value(c).unwrap());
            if let Some(ref cursor) = cursor {
                // A retired cursor project must not strand continuation or skip its successor.
                let mut delete = database.begin(7, 11).unwrap();
                let key = document_key(&delete, &cursor.project_key).unwrap();
                database.entity_delete(&mut delete, key).unwrap();
                database.commit(delete).unwrap();
                let mut foreign = database.begin(7, 12).unwrap();
                assert!(recovery_snapshot_with_yield(
                    &database,
                    &mut foreign,
                    Some(cursor),
                    false,
                    || true
                )
                .is_err());
            }
        }
        seen.sort();
        assert_eq!(seen, ["/last", "/second"]);
    }

    #[test]
    fn recovery_snapshot_hydrates_once_despite_legacy_index_rows() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let project_key = "/legacy-duplicates";
        let mut seed = database.begin(7, 11).unwrap();
        let mut projection = empty_projection(11, project_key);
        projection.insert(
            "workItems".to_owned(),
            json!([
                {"id": "work", "taskId": "task", "status": "active"}
            ]),
        );
        projection.insert(
            "narratives".to_owned(),
            json!([
                {"text": "retained-history ".repeat(4096)}
            ]),
        );
        save_projection(&database, &mut seed, project_key, &projection, 2000).unwrap();
        // Simulate retained legacy index entries without rewriting authority.
        for timestamp in 0..1000 {
            let key = updated_index_key(&seed, project_key, timestamp).unwrap();
            database
                .entity_put(&mut seed, key, project_key.as_bytes().to_vec())
                .unwrap();
        }
        database.commit(seed).unwrap();
        let hydrations = projection_hydrations();
        let mut inspect = database.begin(7, 11).unwrap();
        let first: Value = serde_json::from_slice(
            &recovery_snapshot(&database, &mut inspect, None, false).unwrap(),
        )
        .unwrap();
        assert_eq!(projection_hydrations() - hydrations, 1);
        assert_eq!(first["projects"].as_array().unwrap().len(), 1);
        assert_eq!(first["projects"][0]["workItems"][0]["taskId"], "task");
        assert_eq!(first["capped"], false);
        let mut settle = database.begin(7, 11).unwrap();
        projection.insert(
            "workItems".to_owned(),
            json!([
                {"id": "work", "taskId": "task", "status": "completed"}
            ]),
        );
        save_projection(&database, &mut settle, project_key, &projection, 3000).unwrap();
        database.commit(settle).unwrap();
        let hydrations = projection_hydrations();
        let mut inspect = database.begin(7, 11).unwrap();
        let last: Value = serde_json::from_slice(
            &recovery_snapshot(&database, &mut inspect, None, false).unwrap(),
        )
        .unwrap();
        assert_eq!(last, json!({"projects": [], "capped": false}));
        assert_eq!(
            projection_hydrations(),
            hydrations,
            "settlement published a negative summary"
        );
    }

    #[test]
    fn recovery_snapshot_pages_past_empty_work_and_retired_cursor_projects() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut seed = database.begin(7, 11).unwrap();
        for index in 0..1001 {
            let project_key = format!("/project-{index}");
            save_projection(
                &database,
                &mut seed,
                &project_key,
                &empty_projection(11, &project_key),
                50,
            )
            .unwrap();
        }
        database.commit(seed).unwrap();
        let mut inspect = database.begin(7, 11).unwrap();
        let first: Value = serde_json::from_slice(
            &recovery_snapshot_with_yield(&database, &mut inspect, None, false, || false).unwrap(),
        )
        .unwrap();
        assert_eq!(first["projects"], json!([]));
        assert_eq!(first["capped"], true);
        let cursor: RecoveryCursor = serde_json::from_value(first["nextCursor"].clone()).unwrap();
        // Update-order continuations of older engines are refused, never reinterpreted.
        assert!(serde_json::from_value::<RecoveryCursor>(json!({
            "updatedAt": 50, "ownerUserId": 11, "projectKey": cursor.project_key,
        }))
        .is_err());
        let mut settlement = database.begin(7, 11).unwrap();
        let projection = load_projection(&database, &mut settlement, &cursor.project_key).unwrap();
        save_projection(
            &database,
            &mut settlement,
            &cursor.project_key,
            &projection,
            100,
        )
        .unwrap();
        database.commit(settlement).unwrap();
        let mut inspect = database.begin(7, 11).unwrap();
        let last: Value = serde_json::from_slice(
            &recovery_snapshot_with_yield(&database, &mut inspect, Some(&cursor), false, || false)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(last, json!({"projects": [], "capped": false}));
        let mut foreign = database.begin(7, 12).unwrap();
        assert!(recovery_snapshot(&database, &mut foreign, Some(&cursor), false).is_err());
        let mut delete = database.begin(7, 11).unwrap();
        database
            .entity_delete(
                &mut delete,
                document_key(&inspect, &cursor.project_key).unwrap(),
            )
            .unwrap();
        database.commit(delete).unwrap();
        let mut inspect = database.begin(7, 11).unwrap();
        let exact: Value = serde_json::from_slice(
            &recovery_snapshot_with_yield(&database, &mut inspect, None, false, || false).unwrap(),
        )
        .unwrap();
        assert_eq!(exact, json!({"projects": [], "capped": false}));
    }

    #[test]
    fn recovery_snapshot_settles_every_active_project_across_page_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut seed = database.begin(7, 11).unwrap();
        for index in 0..1001 {
            let project_key = format!("/project-{index}");
            let mut projection = empty_projection(11, &project_key);
            projection.insert("workItems".to_owned(), json!([
                {"id": format!("work-{index}"), "taskId": format!("task-{index}"), "status": "active"}
            ]));
            save_projection(&database, &mut seed, &project_key, &projection, 50).unwrap();
        }
        database.commit(seed).unwrap();
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let mut inspect = database.begin(7, 11).unwrap();
            let page: Value = serde_json::from_slice(
                &recovery_snapshot(&database, &mut inspect, cursor.as_ref(), false).unwrap(),
            )
            .unwrap();
            let mut settle = database.begin(7, 11).unwrap();
            for project in page["projects"].as_array().unwrap() {
                let key = project["projectKey"].as_str().unwrap();
                assert!(seen.insert(key.to_owned()));
                let mut projection = load_projection(&database, &mut settle, key).unwrap();
                projection.insert("workItems".to_owned(), json!([]));
                save_projection(&database, &mut settle, key, &projection, 100).unwrap();
            }
            database.commit(settle).unwrap();
            if page["capped"] == false {
                break;
            }
            cursor = Some(serde_json::from_value(page["nextCursor"].clone()).unwrap());
        }
        assert_eq!(seen.len(), 1001);
    }

    #[test]
    fn recovery_snapshot_returns_only_active_work() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        for (project_key, task_id, timestamp) in
            [("/older", "task-older", 1), ("/newer", "task-newer", 2)]
        {
            let mut transaction = database.begin(7, 11).unwrap();
            let work_id = format!("pw_{:x}", Sha256::digest(task_id.as_bytes()))[..27].to_owned();
            command(
                &database,
                &mut transaction,
                &CommandRequest {
                    project_key: project_key.to_owned(),
                    action: CommandAction::WorkStart,
                    payload: json!({
                        "work_item": {
                            "id": work_id,
                            "taskId": task_id,
                            "conversationId": "conversation",
                            "title": task_id,
                            "trigger": "file_write",
                            "status": "active",
                            "changedPaths": [],
                            "artifacts": [],
                            "resultSummary": "",
                            "startedAt": timestamp,
                            "finishedAt": null,
                            "_titlePriority": 1,
                            "_titleRefined": false
                        }
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                    timestamp,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
        }

        let mut finish = database.begin(7, 11).unwrap();
        let older_work_id = format!("pw_{:x}", Sha256::digest(b"task-older"))[..27].to_owned();
        command(
            &database,
            &mut finish,
            &CommandRequest {
                project_key: "/older".to_owned(),
                action: CommandAction::WorkFinish,
                payload: json!({
                    "work_id": older_work_id,
                    "status": "completed",
                    "result_summary": "done"
                })
                .as_object()
                .unwrap()
                .clone(),
                timestamp: 3,
            },
        )
        .unwrap();
        database.commit(finish).unwrap();

        let mut inspect = database.begin(7, 11).unwrap();
        let snapshot: Value = serde_json::from_slice(
            &recovery_snapshot(&database, &mut inspect, None, false).unwrap(),
        )
        .unwrap();
        assert_eq!(snapshot["capped"], false);
        assert_eq!(snapshot["projects"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["projects"][0]["ownerUserId"], 11);
        assert_eq!(snapshot["projects"][0]["projectKey"], "/newer");
        assert_eq!(
            snapshot["projects"][0]["workItems"][0]["taskId"],
            "task-newer"
        );
        assert!(snapshot["projects"][0]["workItems"][0]
            .get("_titlePriority")
            .is_none());
    }

    #[test]
    fn a_restart_interruption_is_terminal_and_supersedes_only_a_recorded_cancel() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let run = |database: &mut AuthorityDatabase, action, payload: Value, timestamp| {
            let mut transaction = database.begin(7, 11).unwrap();
            let result: Value = serde_json::from_slice(
                &command(
                    database,
                    &mut transaction,
                    &CommandRequest {
                        project_key: "/project".to_owned(),
                        action,
                        payload: payload.as_object().unwrap().clone(),
                        timestamp,
                    },
                )
                .unwrap(),
            )
            .unwrap();
            if !result["event"].is_null() {
                database.commit(transaction).unwrap();
            }
            result
        };
        let work_id =
            |task: &str| format!("pw_{:x}", Sha256::digest(task.as_bytes()))[..27].to_owned();
        for task in ["drained", "legacy", "stopped"] {
            run(
                &mut database,
                CommandAction::WorkStart,
                json!({"work_item": {
                    "id": work_id(task), "taskId": task, "conversationId": task,
                    "title": task, "trigger": "file_write", "status": "active",
                    "changedPaths": [], "artifacts": [], "resultSummary": "",
                    "startedAt": 1, "finishedAt": null, "_titlePriority": 1,
                    "_titleRefined": false}}),
                1,
            );
        }
        let finish = |status: &str, task: &str| json!({"work_id": work_id(task), "status": status, "result_summary": task});
        run(
            &mut database,
            CommandAction::WorkFinish,
            finish("interrupted", "drained"),
            2,
        );
        run(
            &mut database,
            CommandAction::WorkFinish,
            finish("cancelled", "legacy"),
            2,
        );
        run(
            &mut database,
            CommandAction::WorkFinish,
            finish("cancelled", "stopped"),
            2,
        );
        // Interrupted is terminal: a later finish changes nothing.
        let later = run(
            &mut database,
            CommandAction::WorkFinish,
            finish("completed", "drained"),
            3,
        );
        assert!(later["event"].is_null());

        let mut inspect = database.begin(7, 11).unwrap();
        let snapshot: Value = serde_json::from_slice(
            &recovery_snapshot(&database, &mut inspect, None, true).unwrap(),
        )
        .unwrap();
        drop(inspect);
        assert_eq!(snapshot["includesCancelled"], true);
        let mut cancelled = snapshot["projects"][0]["cancelledWorkItems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["taskId"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        cancelled.sort();
        assert_eq!(cancelled, ["legacy", "stopped"]);

        let repaired = run(
            &mut database,
            CommandAction::WorkFinish,
            finish("interrupted", "legacy"),
            4,
        );
        assert_eq!(repaired["event"]["kind"], "work_finished");
        let replay = run(
            &mut database,
            CommandAction::WorkFinish,
            finish("interrupted", "legacy"),
            5,
        );
        assert!(replay["event"].is_null());
        let statuses = repaired["projection"]["workItems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["taskId"].as_str().unwrap().to_owned(),
                    item["status"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(statuses["drained"], "interrupted");
        assert_eq!(statuses["legacy"], "interrupted");
        assert_eq!(statuses["stopped"], "cancelled");
        // The drain wrote one work_result row; the repair reuses the cancel's row.
        let rows = repaired["projection"]["narratives"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "work_result")
            .count();
        assert_eq!(rows, 3);

        let mut rebuild_tx = database.begin(7, 11).unwrap();
        let rebuilt: Value =
            serde_json::from_slice(&rebuild(&database, &mut rebuild_tx, "/project", 6).unwrap())
                .unwrap();
        assert_eq!(
            rebuilt["projection"]["workItems"],
            repaired["projection"]["workItems"]
        );
    }

    #[test]
    fn threshold_commit_installs_checkpoint_and_retires_old_event_indexes() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let project_key = "/checkpoint";
        let mut seed = database.begin(7, 11).unwrap();
        let mut projection = empty_projection(11, project_key);
        projection.insert("headSequence".to_owned(), Value::from(1199_u64));
        save_projection(&database, &mut seed, project_key, &projection, 1).unwrap();
        let project_stream = stream_key(&seed, project_key).unwrap();
        database
            .stream_append(
                &mut seed,
                project_stream,
                1,
                vec![StreamEvent::new(1, "seed", b"seed".to_vec()).unwrap()],
            )
            .unwrap();
        let first_index = event_index_key(&seed, project_key, 1).unwrap();
        database
            .entity_put(&mut seed, first_index, position(1, 1))
            .unwrap();
        let retained_index = event_index_key(&seed, project_key, 602).unwrap();
        database
            .entity_put(&mut seed, retained_index, position(1, 1))
            .unwrap();
        database.commit(seed).unwrap();

        let mut checkpoint = database.begin(7, 11).unwrap();
        let response = command(
            &database,
            &mut checkpoint,
            &CommandRequest {
                project_key: project_key.to_owned(),
                action: CommandAction::NarrativeAdd,
                payload: json!({"text": "checkpoint", "kind": "note"})
                    .as_object()
                    .unwrap()
                    .clone(),
                timestamp: 2,
            },
        )
        .unwrap();
        let response: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(response["event"]["projectSequence"], 1200);
        assert_eq!(response["projection"]["headSequence"], 1201);
        database.commit(checkpoint).unwrap();

        let mut inspect = database.begin(7, 11).unwrap();
        let first_index = event_index_key(&inspect, project_key, 1).unwrap();
        assert!(database
            .entity_get(&mut inspect, &first_index)
            .unwrap()
            .is_none());
        let retained_index = event_index_key(&inspect, project_key, 602).unwrap();
        assert_eq!(
            database.entity_get(&mut inspect, &retained_index).unwrap(),
            Some(position(1, 1))
        );
        let checkpoint_document = checkpoint_key(&inspect, project_key).unwrap();
        assert!(versioned_document::get_value_with_blob_owner_bounded(
            &database,
            &mut inspect,
            &checkpoint_document,
            "project_brain_checkpoints",
            project_key,
            11,
            usize::MAX,
        )
        .unwrap()
        .is_some());
        drop(inspect);

        let mut remove_projection = database.begin(7, 11).unwrap();
        let projection_key = document_key(&remove_projection, project_key).unwrap();
        database
            .entity_delete(&mut remove_projection, projection_key)
            .unwrap();
        database.commit(remove_projection).unwrap();

        let mut rebuild_transaction = database.begin(7, 11).unwrap();
        let rebuilt = rebuild(&database, &mut rebuild_transaction, project_key, 3).unwrap();
        let rebuilt: Value = serde_json::from_slice(&rebuilt).unwrap();
        assert_eq!(rebuilt["headSequence"], 1201);
        assert_eq!(rebuilt["checkpointSequence"], 1201);
        assert_eq!(rebuilt["replayedEvents"], 0);
        assert_eq!(rebuilt["projection"]["narratives"][0]["text"], "checkpoint");
        database.commit(rebuild_transaction).unwrap();
    }

    /// The second checkpoint of a busy project: the first retained event
    /// indexes from 602, 1,200 more events cross the threshold again, and the
    /// new checkpoint at 2,402 retires the 1,201 rows below 1,803. Returns the
    /// command response, every index row left, and the overlay's entry count
    /// before and after the checkpoint commit.
    #[allow(clippy::type_complexity)]
    fn second_checkpoint(overlay: bool) -> (Value, Vec<(Vec<u8>, Vec<u8>)>, usize, usize) {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database.set_write_overlay_for_test(overlay);
        let project_key = SECOND_CHECKPOINT_PROJECT;
        seed_second_checkpoint(&mut database);
        let mut unrelated = database.begin(7, 11).unwrap();
        database
            .entity_put(
                &mut unrelated,
                EntityKey::new(7, 11, "unrelated", b"pending").unwrap(),
                b"keep".to_vec(),
            )
            .unwrap();
        database.commit(unrelated).unwrap();
        let pending = database.entity_overlay_entries_for_test();

        let mut checkpoint = database.begin(7, 11).unwrap();
        let response = command(&database, &mut checkpoint, &second_checkpoint_request()).unwrap();
        database.commit(checkpoint).unwrap();
        let after = database.entity_overlay_entries_for_test();
        let rows = project_index_rows(&database, project_key);
        (
            serde_json::from_slice(&response).unwrap(),
            rows,
            pending,
            after,
        )
    }

    const SECOND_CHECKPOINT_PROJECT: &str = "/second-checkpoint";

    fn second_checkpoint_request() -> CommandRequest {
        CommandRequest {
            project_key: SECOND_CHECKPOINT_PROJECT.to_owned(),
            action: CommandAction::NarrativeAdd,
            payload: json!({"text": "second checkpoint", "kind": "note"})
                .as_object()
                .unwrap()
                .clone(),
            timestamp: 2,
        }
    }

    fn project_index_rows(
        database: &AuthorityDatabase,
        project_key: &str,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut inspect = database.begin(7, 11).unwrap();
        let (start, end) = EntityKey::prefix_range(
            7,
            11,
            PROJECT_BRAIN_EVENT_INDEX_NAMESPACE,
            &project_digest(project_key),
        )
        .unwrap();
        let mut rows = Vec::new();
        let mut cursor = start;
        loop {
            let page = database
                .entity_scan(
                    &mut inspect,
                    &cursor,
                    &end,
                    crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS,
                )
                .unwrap();
            let Some((last, _)) = page.last() else { break };
            let mut successor = last.key_bytes().to_vec();
            successor.push(0);
            cursor =
                EntityKey::new(7, 11, PROJECT_BRAIN_EVENT_INDEX_NAMESPACE, &successor).unwrap();
            rows.extend(
                page.into_iter()
                    .map(|(key, value)| (key.key_bytes().to_vec(), value)),
            );
        }
        rows
    }

    fn seed_second_checkpoint(database: &mut AuthorityDatabase) {
        let project_key = SECOND_CHECKPOINT_PROJECT;
        let mut seed = database.begin(7, 11).unwrap();
        let mut projection = empty_projection(11, project_key);
        projection.insert("headSequence".to_owned(), Value::from(2400_u64));
        projection.insert("checkpointSequence".to_owned(), Value::from(1201_u64));
        save_projection(database, &mut seed, project_key, &projection, 1).unwrap();
        let project_stream = stream_key(&seed, project_key).unwrap();
        database
            .stream_append(
                &mut seed,
                project_stream,
                1,
                vec![StreamEvent::new(1, "seed", b"seed".to_vec()).unwrap()],
            )
            .unwrap();
        for sequence in 602..=2400 {
            let index = event_index_key(&seed, project_key, sequence).unwrap();
            database
                .entity_put(&mut seed, index, position(1, 1))
                .unwrap();
        }
        database.commit(seed).unwrap();
    }

    #[test]
    fn checkpoint_index_retirement_conflicts_with_an_index_insert_after_its_scan() {
        // The scan that enumerates the retired rows is their only witness:
        // a row inserted into the range after it must refuse the commit.
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database.set_write_overlay_for_test(true);
        seed_second_checkpoint(&mut database);
        let before = project_index_rows(&database, SECOND_CHECKPOINT_PROJECT);
        let mut checkpoint = database.begin(7, 11).unwrap();
        command(&database, &mut checkpoint, &second_checkpoint_request()).unwrap();
        let mut insertion = database.begin(7, 11).unwrap();
        let inserted = event_index_key(&insertion, SECOND_CHECKPOINT_PROJECT, 1).unwrap();
        database
            .entity_put(&mut insertion, inserted.clone(), position(1, 1))
            .unwrap();
        database.commit(insertion).unwrap();
        assert_eq!(
            database.commit(checkpoint).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut expected = before;
        expected.insert(0, (inserted.key_bytes().to_vec(), position(1, 1)));
        assert_eq!(
            project_index_rows(&database, SECOND_CHECKPOINT_PROJECT),
            expected
        );
    }

    /// After a crash at any VFS operation of the checkpoint commit, the reopened
    /// store holds either the whole old state (checkpoint 1,201, indexes from
    /// 602) or the whole new one (checkpoint 2,402, indexes from 1,803): the
    /// 1,201 index tombstones never land apart from the checkpoint.
    fn assert_checkpoint_recovers_one_atomic_prefix(
        vfs: std::sync::Arc<crate::vfs::DeterministicVfs>,
    ) {
        vfs.crash().unwrap();
        vfs.arm_fault(None).unwrap();
        let database =
            AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
        let mut read = database.begin(7, 11).unwrap();
        let projection = load_projection(&database, &mut read, SECOND_CHECKPOINT_PROJECT).unwrap();
        let first = |rows: &[(Vec<u8>, Vec<u8>)]| {
            rows.first()
                .map(|(key, _)| u64::from_be_bytes(key[32..40].try_into().unwrap()))
        };
        let rows = project_index_rows(&database, SECOND_CHECKPOINT_PROJECT);
        let sequence = |name: &str| projection.get(name).and_then(Value::as_u64);
        match sequence("checkpointSequence") {
            Some(1201) => {
                assert_eq!(sequence("headSequence"), Some(2400));
                assert_eq!((rows.len(), first(&rows)), (1799, Some(602)));
            }
            Some(2402) => {
                assert_eq!(sequence("headSequence"), Some(2402));
                assert_eq!((rows.len(), first(&rows)), (600, Some(1803)));
            }
            other => panic!(
                "partial checkpoint recovered: checkpointSequence {other:?}, {} rows",
                rows.len()
            ),
        }
    }

    fn faulted_checkpoint(
        fault: Option<crate::vfs::FaultRule>,
    ) -> std::sync::Arc<crate::vfs::DeterministicVfs> {
        use crate::vfs::Vfs;
        let vfs = std::sync::Arc::new(crate::vfs::DeterministicVfs::new(None));
        vfs.create_dir(std::path::Path::new("/data")).unwrap();
        vfs.sync_directory(std::path::Path::new("/")).unwrap();
        let mut database =
            AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone())
                .unwrap();
        database.set_write_overlay_for_test(true);
        seed_second_checkpoint(&mut database);
        vfs.arm_fault(None).unwrap();
        vfs.arm_fault(fault).unwrap();
        let mut checkpoint = database.begin(7, 11).unwrap();
        if command(&database, &mut checkpoint, &second_checkpoint_request()).is_ok() {
            let _ = database.commit(checkpoint);
        }
        drop(database);
        vfs
    }

    #[test]
    fn every_checkpoint_commit_fault_recovers_one_atomic_prefix() {
        use crate::vfs::{FaultAction, FaultRule, Operation};
        let baseline = faulted_checkpoint(None);
        let trace = baseline.trace().unwrap();
        assert_checkpoint_recovers_one_atomic_prefix(baseline);
        for operation_number in 1..=trace.len() as u64 {
            assert_checkpoint_recovers_one_atomic_prefix(faulted_checkpoint(Some(FaultRule {
                operation_number,
                action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
            })));
        }
        for (index, operation) in trace.iter().enumerate() {
            if operation == &Operation::Write {
                assert_checkpoint_recovers_one_atomic_prefix(faulted_checkpoint(Some(FaultRule {
                    operation_number: index as u64 + 1,
                    action: FaultAction::ShortWrite(7),
                })));
            }
        }
    }

    #[test]
    fn checkpoint_install_retires_old_event_indexes_without_draining_the_overlay() {
        let (structural_response, structural_rows, _, _) = second_checkpoint(false);
        let (response, rows, pending, after) = second_checkpoint(true);
        assert_eq!(response["projection"]["headSequence"], 2402);
        let sequences: Vec<u64> = rows
            .iter()
            .map(|(key, _)| u64::from_be_bytes(key[32..40].try_into().unwrap()))
            .collect();
        assert_eq!(sequences, (1803..=2402).collect::<Vec<u64>>());
        assert!(pending > 0, "the fixture left no pending overlay write");
        assert!(after > pending,
            "the checkpoint drained {pending} pending overlay entries to {after}: it took the tree path");
        assert_eq!((response, rows), (structural_response, structural_rows));
    }
}

#[cfg(test)]
mod demand_retention_tests {
    use super::*;
    fn apply(database: &mut AuthorityDatabase, action: CommandAction, payload: Value) -> Value {
        let mut transaction = database.begin(7, 11).unwrap();
        let bytes = command(
            database,
            &mut transaction,
            &CommandRequest {
                project_key: "/demand-project".to_owned(),
                action,
                payload: payload.as_object().unwrap().clone(),
                timestamp: 1000,
            },
        )
        .unwrap();
        database.commit(transaction).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }
    #[test]
    fn active_project_list_includes_every_project_beyond_the_former_page_quota() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        for ordinal in 0..1001 {
            let key = format!("/active-demand-{ordinal:04}");
            let mut projection = empty_projection(11, &key);
            projection.insert(
                "workItems".to_owned(),
                json!([{"id":"work","taskId":"task","status":"active"}]),
            );
            save_projection(&database, &mut transaction, &key, &projection, ordinal + 1).unwrap();
        }
        database.commit(transaction).unwrap();
        drop(database);
        let database = AuthorityDatabase::open(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        let value: Value =
            serde_json::from_slice(&list_active(&database, &mut transaction).unwrap()).unwrap();
        assert_eq!(value["projects"].as_array().unwrap().len(), 1001);
        assert_eq!(value["projects"][1000]["projectKey"], "/active-demand-0000");
        let mut foreign = database.begin(7, 12).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&list_active(&database, &mut foreign).unwrap())
                .unwrap(),
            json!({"projects":[]})
        );
    }

    #[test]
    fn project_history_demand_preserves_all_collections_after_reopen_relink_and_new_commands() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        for ordinal in 0..121 {
            let task_id = format!("task-{ordinal}");
            let digest = format!("{:x}", Sha256::digest(task_id.as_bytes()));
            apply(
                &mut database,
                CommandAction::WorkStart,
                json!({"work_item":{
                "id":format!("pw_{}",&digest[..24]),"taskId":task_id,"conversationId":"conversation",
                "title":"Demand work","trigger":"file_write","status":"active",
                "changedPaths":[],"artifacts":[],"resultSummary":"","startedAt":ordinal,
                "finishedAt":null,"_titlePriority":100,"_titleRefined":false}}),
            );
        }
        let mut transaction = database.begin(7, 11).unwrap();
        let mut projection =
            load_projection(&database, &mut transaction, "/demand-project").unwrap();
        assert_eq!(projection["workItems"].as_array().unwrap().len(), 121);
        let work_id = projection["workItems"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        for ordinal in 0..121 {
            projection["workItems"].as_array_mut().unwrap().push(json!({"id":format!("terminal-{ordinal}"),"status":"completed","finishedAt":ordinal}));
        }
        for ordinal in 0..601 {
            let sequence = projection["headSequence"].as_u64().unwrap() + 1;
            let event = json!({"projectSequence":sequence,"timestamp":2000+ordinal,"kind":"narrative_added",
                "payload":{"narrativeKind":"note","text":format!("history-{ordinal}")}});
            append_event(
                &database,
                &mut transaction,
                "/demand-project",
                &event,
                sequence,
                2000 + ordinal,
            )
            .unwrap();
            fold_event(&mut projection, &event).unwrap();
        }
        for ordinal in 0..1101 {
            let sequence = projection["headSequence"].as_u64().unwrap() + 1;
            let event = json!({"projectSequence":sequence,"timestamp":3000+ordinal,
                "kind":"cursor_confirmed","payload":{"conversationId":format!("cursor-{ordinal}"),"deliveredSequence":1}});
            append_event(
                &database,
                &mut transaction,
                "/demand-project",
                &event,
                sequence,
                3000 + ordinal,
            )
            .unwrap();
            fold_event(&mut projection, &event).unwrap();
        }
        for ordinal in 0..151 {
            projection["watch"].as_array_mut().unwrap().push(
                json!({"id":format!("watch-{ordinal}"),"text":"retained","updatedAt":ordinal}),
            );
            projection["checkers"]
                .as_array_mut()
                .unwrap()
                .push(json!({"checkerId":format!("checker-{ordinal}"),"version":1}));
        }
        for ordinal in 0..301 {
            projection["charter"]["decisions"]
                .as_array_mut()
                .unwrap()
                .push(json!({"decisionId":format!("decision-{ordinal}")}));
        }
        save_projection(
            &database,
            &mut transaction,
            "/demand-project",
            &projection,
            1000,
        )
        .unwrap();
        database.commit(transaction).unwrap();
        let changed = apply(
            &mut database,
            CommandAction::WorkChange,
            json!({"work_id":work_id,
            "changed_paths":(0..401).map(|n|format!("src/path-{n}")).collect::<Vec<_>>(),
            "artifacts":(0..151).map(|n|json!({"id":format!("artifact-{n}")})).collect::<Vec<_>>()}),
        );
        let item = changed["projection"]["workItems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == work_id)
            .unwrap();
        assert_eq!(item["changedPaths"].as_array().unwrap().len(), 401);
        assert_eq!(item["artifacts"].as_array().unwrap().len(), 151);
        apply(
            &mut database,
            CommandAction::WorkFinish,
            json!({"work_id":work_id,"status":"completed","result_summary":"complete"}),
        );
        apply(
            &mut database,
            CommandAction::CheckerRegister,
            json!({"definition":{"checkerId":"checker-new","version":1,
            "label":"new","argv":["true"],"cwd":"/demand-project","pathGlobs":["**"],"timeoutMs":100,"enabled":true}}),
        );
        apply(
            &mut database,
            CommandAction::WatchAdd,
            json!({"item":{"id":"watch-new","kind":"concern","text":"new","status":"active",
            "sourceConversationId":"conversation","createdAt":1000,"updatedAt":1000,"latestResult":null}}),
        );
        apply(
            &mut database,
            CommandAction::DecisionPromote,
            json!({"decision":{"decisionId":"decision-new","text":"new",
            "checkerRef":{"id":"checker-new","version":1},"sourceConversationId":"conversation","sourceTurnId":"turn", "latestVerification":null}}),
        );
        drop(database);
        let database = AuthorityDatabase::open(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        let retained = load_projection(&database, &mut transaction, "/demand-project").unwrap();
        eprintln!("project_history_demand: retained projection {} JSON bytes; 242 work items, 1101 cursors, 152 checkers/watch, 302 decisions",serde_json::to_vec(&retained).unwrap().len());
        assert_eq!(retained["workItems"].as_array().unwrap().len(), 242);
        assert_eq!(retained["cursors"].as_object().unwrap().len(), 1101);
        assert_eq!(retained["narratives"][0]["text"], "history-0");
        assert!(retained["narratives"].as_array().unwrap().len() > 601);
        assert_eq!(retained["checkers"].as_array().unwrap().len(), 152);
        assert_eq!(retained["watch"].as_array().unwrap().len(), 152);
        assert_eq!(
            retained["charter"]["decisions"].as_array().unwrap().len(),
            302
        );
        let merged = merge_relinked_projections(
            11,
            "/renamed",
            &empty_projection(11, "/renamed"),
            &retained,
        )
        .unwrap();
        for field in ["workItems", "checkers", "watch"] {
            assert_eq!(merged[field], retained[field], "{field}");
        }
        let mut merged_texts = merged["narratives"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["text"].as_str().unwrap())
            .collect::<Vec<_>>();
        let mut retained_texts = retained["narratives"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["text"].as_str().unwrap())
            .collect::<Vec<_>>();
        merged_texts.sort();
        retained_texts.sort();
        assert_eq!(merged_texts, retained_texts);
        assert_eq!(
            merged["charter"]["decisions"],
            retained["charter"]["decisions"]
        );
        let mut divergent = retained.clone();
        divergent["checkers"][0]["label"] = json!("conflicting identity");
        assert!(merge_relinked_projections(11, "/renamed", &retained, &divergent).is_err());
        let mut foreign = database.begin(7, 12).unwrap();
        assert!(
            load_projection(&database, &mut foreign, "/demand-project").unwrap()["workItems"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod demand_chunk_tests {
    use super::*;
    #[test]
    fn claimed_large_chunk_headers_do_not_allocate_the_declared_event_and_missing_data_fails_closed(
    ) {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        for (label, count, total, body) in [
            ("shape", 2_u32, 1_u32, vec![b'x']),
            (
                "missing",
                (u32::MAX as usize).div_ceil(EVENT_CHUNK_BYTES) as u32,
                u32::MAX,
                vec![b'x'; EVENT_CHUNK_BYTES],
            ),
            ("digest", 1_u32, 1_u32, vec![b'x']),
        ] {
            let mut transaction = database.begin(7, 11).unwrap();
            let key = stream_key(&transaction, label).unwrap();
            let mut payload = Vec::new();
            payload.extend_from_slice(EVENT_CHUNK_MAGIC);
            payload.extend_from_slice(&1_u64.to_be_bytes());
            payload.extend_from_slice(&0_u32.to_be_bytes());
            payload.extend_from_slice(&count.to_be_bytes());
            payload.extend_from_slice(&total.to_be_bytes());
            payload.extend_from_slice(&[0; 32]);
            payload.extend_from_slice(&body);
            database
                .stream_append(
                    &mut transaction,
                    key.clone(),
                    1,
                    vec![StreamEvent::new(1, "semantic_event_chunk", payload).unwrap()],
                )
                .unwrap();
            database.commit(transaction).unwrap();
            let mut read = database.begin(7, 11).unwrap();
            assert_eq!(
                decode_event_chunks(&database, &mut read, &key, 1)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn continue_checkpoint_retirement_survives_sparse_and_small_relinked_checkpoints() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();

        // Case 1: checkpointSequence <= PROJECT_BRAIN_EVENT_CHECKPOINT_TAIL must not underflow.
        {
            let mut tx = database.begin(7, 11).unwrap();
            let mut small_proj = Map::new();
            small_proj.insert("checkpointSequence".to_owned(), Value::from(42u64));
            continue_checkpoint_retirement(&database, &mut tx, "/relinked-small", &small_proj)
                .expect("small checkpoint sequence must not underflow");
        }

        // Case 2: relinked scope jumps checkpointSequence > 600 leaving a gap at
        // `checkpointSequence - 600 + 1` (e.g., index has seq 1 and seq 701, missing 102).
        {
            let mut setup_tx = database.begin(7, 11).unwrap();
            let ev1 = json!({"kind": "note", "projectSequence": 1});
            append_event(&database, &mut setup_tx, "/relinked-sparse", &ev1, 1, 1000).unwrap();
            let ev701 = json!({"kind": "projection_checkpoint", "projectSequence": 701});
            append_event(
                &database,
                &mut setup_tx,
                "/relinked-sparse",
                &ev701,
                701,
                2000,
            )
            .unwrap();
            database.commit(setup_tx).unwrap();
        }
        let mut tx = database.begin(7, 11).unwrap();
        let mut sparse_proj = Map::new();
        sparse_proj.insert("checkpointSequence".to_owned(), Value::from(701u64));
        continue_checkpoint_retirement(&database, &mut tx, "/relinked-sparse", &sparse_proj)
            .expect("sparse relinked checkpoint must fall back to earliest retained index key");
        database.commit(tx).unwrap();
    }
}
