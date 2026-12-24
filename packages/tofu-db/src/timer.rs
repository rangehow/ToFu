//! Durable owner-scoped timer definitions and idempotent poll progress.
//!
//! Timer documents are tenant-global only to support the internal active feed;
//! every read verifies the embedded owner and exact ID claim. Owner-local
//! counts/indexes enforce resource limits, while immutable poll rows and their
//! logical poll-ID claims commit with watcher progress in one OCC transaction.

use std::io;

use serde_json::{json, Map, Value};
use tofu_contracts::timer_management::{
    matches_timer_creator_evidence, permits_timer_creator_evidence, CREATOR_EVIDENCE_NAMESPACE,
};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::conversation_header::TENANT_GLOBAL_OWNER_ID;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{
    MAX_ENTITY_RANGE_ROWS, MAX_LEGACY_DOCUMENT_BYTES, MAX_TIMER_DOCUMENT_BYTES,
    MAX_TIMER_GLOBAL_ACTIVE_ROWS, MAX_TIMER_ID_CHARACTERS, MAX_TIMER_LIST_ROWS,
    MAX_TIMER_POLL_DOCUMENT_BYTES, MAX_TIMER_POLL_ROWS, TIMER_ACTIVE_COUNT_NAMESPACE,
    TIMER_CONVERSATION_INDEX_NAMESPACE, TIMER_DOCUMENT_NAMESPACE,
    TIMER_GLOBAL_ACTIVE_CREATED_INDEX_NAMESPACE, TIMER_ID_CLAIM_NAMESPACE,
    TIMER_POLL_DOCUMENT_NAMESPACE, TIMER_POLL_ID_CLAIM_NAMESPACE, TIMER_POLL_SEQUENCE_NAMESPACE,
    TIMER_POLL_TIME_INDEX_NAMESPACE, TIMER_STATUS_CREATED_INDEX_NAMESPACE,
    TIMER_TOTAL_COUNT_NAMESPACE,
};
use crate::versioned_document::{self, PutRequest};

#[path = "timer_transport.rs"]
mod model_transport;

const LOGICAL_NAMESPACE: &str = "timers";
const COUNT_KEY: &[u8] = b"count";
const POLL_SEQUENCE_KEY: &[u8] = b"sequence";

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn conflict(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, message)
}

fn owner_key(tx: &AuthorityTransaction, namespace: &str, raw: &[u8]) -> io::Result<EntityKey> {
    EntityKey::new(tx.tenant_id(), tx.owner_user_id(), namespace, raw)
}

fn global_key(tx: &AuthorityTransaction, namespace: &str, raw: &[u8]) -> io::Result<EntityKey> {
    EntityKey::new(tx.tenant_id(), TENANT_GLOBAL_OWNER_ID, namespace, raw)
}

fn document_key(tx: &AuthorityTransaction, timer_id: &str) -> io::Result<EntityKey> {
    global_key(tx, TIMER_DOCUMENT_NAMESPACE, timer_id.as_bytes())
}

fn id_claim_key(tx: &AuthorityTransaction, timer_id: &str) -> io::Result<EntityKey> {
    global_key(tx, TIMER_ID_CLAIM_NAMESPACE, timer_id.as_bytes())
}

fn count_key(tx: &AuthorityTransaction, namespace: &str) -> io::Result<EntityKey> {
    owner_key(tx, namespace, COUNT_KEY)
}

fn namespace_range(
    tx: &AuthorityTransaction,
    namespace: &str,
) -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(tx.tenant_id(), tx.owner_user_id(), namespace, b"")
}

fn global_namespace_range(
    tx: &AuthorityTransaction,
    namespace: &str,
) -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(tx.tenant_id(), TENANT_GLOBAL_OWNER_ID, namespace, b"")
}

fn descending_text(output: &mut Vec<u8>, value: &str) {
    for byte in value.bytes() {
        output.extend_from_slice(&[!byte, 0]);
    }
    output.push(u8::MAX);
}

fn ascending_text(output: &mut Vec<u8>, value: &str) {
    for byte in value.bytes() {
        output.extend_from_slice(&[byte, u8::MAX]);
    }
    output.push(0);
}

fn status_index_key(
    tx: &AuthorityTransaction,
    document: &Map<String, Value>,
) -> io::Result<EntityKey> {
    let status = text_field(document, "status")?;
    let created_at = text_field(document, "created_at")?;
    let timer_id = text_field(document, "id")?;
    status_index_position(tx, u8::from(status != "active"), created_at, timer_id)
}

fn status_index_position(
    tx: &AuthorityTransaction,
    lane: u8,
    created_at: &str,
    timer_id: &str,
) -> io::Result<EntityKey> {
    let mut raw = Vec::with_capacity((created_at.len() + timer_id.len()) * 2 + 3);
    raw.push(lane);
    descending_text(&mut raw, created_at);
    descending_text(&mut raw, timer_id);
    owner_key(tx, TIMER_STATUS_CREATED_INDEX_NAMESPACE, &raw)
}

fn conversation_prefix(conv_id: &str) -> io::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(conv_id.len() + 2);
    raw.extend_from_slice(
        &u16::try_from(conv_id.len())
            .map_err(|_| invalid_input("timer conversation ID is too long"))?
            .to_be_bytes(),
    );
    raw.extend_from_slice(conv_id.as_bytes());
    Ok(raw)
}

fn conversation_index_key(
    tx: &AuthorityTransaction,
    document: &Map<String, Value>,
) -> io::Result<EntityKey> {
    let mut raw = conversation_prefix(text_field(document, "conv_id")?)?;
    raw.extend_from_slice(text_field(document, "id")?.as_bytes());
    owner_key(tx, TIMER_CONVERSATION_INDEX_NAMESPACE, &raw)
}

fn global_active_index_key(
    tx: &AuthorityTransaction,
    document: &Map<String, Value>,
) -> io::Result<EntityKey> {
    let mut raw = Vec::new();
    ascending_text(&mut raw, text_field(document, "created_at")?);
    raw.extend_from_slice(&owner_field(document)?.to_be_bytes());
    ascending_text(&mut raw, text_field(document, "id")?);
    global_key(tx, TIMER_GLOBAL_ACTIVE_CREATED_INDEX_NAMESPACE, &raw)
}

fn identity_value(document: &Map<String, Value>) -> io::Result<Vec<u8>> {
    serde_json::to_vec(&json!({
        "owner_user_id": owner_field(document)?,
        "id": text_field(document, "id")?,
    }))
    .map_err(|_| invalid_data("timer identity cannot be encoded"))
}

fn text_field<'a>(document: &'a Map<String, Value>, name: &str) -> io::Result<&'a str> {
    document
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("timer text field is malformed"))
}

fn owner_field(document: &Map<String, Value>) -> io::Result<u64> {
    document
        .get("user_id")
        .and_then(Value::as_u64)
        .filter(|owner| *owner > 0)
        .ok_or_else(|| invalid_data("timer owner is malformed"))
}

fn valid_timer_id(timer_id: &str) -> bool {
    !timer_id.is_empty() && timer_id.chars().count() <= MAX_TIMER_ID_CHARACTERS
}

fn validate_document(
    document: &Map<String, Value>,
    expected_owner: u64,
    timer_id: &str,
) -> io::Result<()> {
    if !valid_timer_id(timer_id)
        || document.get("id").and_then(Value::as_str) != Some(timer_id)
        || owner_field(document)? != expected_owner
        || text_field(document, "conv_id")?.is_empty()
        || text_field(document, "status")?.is_empty()
        || document
            .get("tools_config")
            .is_none_or(|value| !value.is_object())
        || [
            "poll_interval",
            "max_polls",
            "poll_count",
            "promotion_streak",
            "fallback_streak",
        ]
        .iter()
        .any(|field| document.get(*field).and_then(Value::as_i64).is_none())
    {
        return Err(invalid_data("timer document is malformed"));
    }
    let encoded = serde_json::to_vec(document)
        .map_err(|_| invalid_data("timer document cannot be encoded"))?;
    if encoded.len() > MAX_TIMER_DOCUMENT_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "timer document exceeds its bound",
        ));
    }
    Ok(())
}

fn read_count(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    namespace: &str,
) -> io::Result<usize> {
    match database.entity_get(tx, &count_key(tx, namespace)?)? {
        None => Ok(0),
        Some(raw) if raw.len() == 8 => {
            usize::try_from(u64::from_le_bytes(raw.try_into().expect("length checked")))
                .ok()
                .ok_or_else(|| invalid_data("timer count cannot be represented"))
        }
        Some(_) => Err(invalid_data("timer count is malformed")),
    }
}

fn write_count(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    namespace: &str,
    count: usize,
) -> io::Result<()> {
    database.entity_put(
        tx,
        count_key(tx, namespace)?,
        u64::try_from(count)
            .map_err(|_| crate::resource_exhaustion::accounting_overflow("timer count overflows"))?
            .to_le_bytes()
            .to_vec(),
    )
}

fn read_document_for_owner(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    expected_owner: u64,
) -> io::Result<Option<Map<String, Value>>> {
    let claim = database.entity_get(tx, &id_claim_key(tx, timer_id)?)?;
    let Some(claim) = claim else {
        if database
            .entity_get(tx, &document_key(tx, timer_id)?)?
            .is_some()
        {
            return Err(invalid_data("timer document has no ID claim"));
        }
        return Ok(None);
    };
    let claimed_owner = serde_json::from_slice::<Value>(&claim)
        .ok()
        .and_then(|value| value.get("owner_user_id").and_then(Value::as_u64))
        .ok_or_else(|| invalid_data("timer ID claim is malformed"))?;
    if claimed_owner != expected_owner {
        return Ok(None);
    }
    let Some(raw) = versioned_document::get_value_with_blob_owner_bounded(
        database,
        tx,
        &document_key(tx, timer_id)?,
        LOGICAL_NAMESPACE,
        timer_id,
        TENANT_GLOBAL_OWNER_ID,
        MAX_TIMER_DOCUMENT_BYTES,
    )?
    else {
        return Err(invalid_data("timer ID claim target is missing"));
    };
    let document = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("timer document is malformed"))?;
    validate_document(&document, expected_owner, timer_id)?;
    Ok(Some(document))
}

fn read_document(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
) -> io::Result<Option<Map<String, Value>>> {
    read_document_for_owner(database, tx, timer_id, tx.owner_user_id())
}

fn current_creator_evidence(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    document: &Map<String, Value>,
) -> io::Result<Option<Value>> {
    let conversation = text_field(document, "conv_id")?;
    let settings = crate::conversation_header::sync_header(database, tx, conversation)?;
    if !settings.is_some_and(|(_, settings)| {
        permits_timer_creator_evidence(conversation, &Value::Object(settings))
    }) {
        return Ok(None);
    }
    let key = owner_key(tx, CREATOR_EVIDENCE_NAMESPACE, timer_id.as_bytes())?;
    let Some(bytes) = database.entity_get(tx, &key)? else {
        return Ok(None);
    };
    let evidence = serde_json::from_slice(&bytes)?;
    if !matches_timer_creator_evidence(document, &evidence) {
        return Err(invalid_data("Timer creator evidence identity mismatch"));
    }
    Ok(Some(evidence))
}

pub(crate) fn cancelled_evaluation_frontier(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    count: i64,
) -> io::Result<bool> {
    Ok(read_document(database, tx, timer_id)?
        .is_some_and(|timer| timer["status"] == "cancelled" && timer["poll_count"] == count))
}

fn put_document(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    document: &Map<String, Value>,
    updated_at_ms: u64,
    expected_version: Option<u64>,
) -> io::Result<()> {
    validate_document(document, tx.owner_user_id(), timer_id)?;
    versioned_document::put_with_blob_owner_bounded(
        database,
        tx,
        PutRequest {
            key: document_key(tx, timer_id)?,
            namespace: LOGICAL_NAMESPACE.to_owned(),
            logical_key: timer_id.to_owned(),
            value_json: serde_json::to_vec(document)
                .map_err(|_| invalid_data("timer document cannot be encoded"))?,
            updated_at_ms,
            expected_version,
        },
        TENANT_GLOBAL_OWNER_ID,
        MAX_TIMER_DOCUMENT_BYTES,
    )?;
    Ok(())
}

fn write_indexes(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    document: &Map<String, Value>,
) -> io::Result<()> {
    let identity = identity_value(document)?;
    database.entity_put(tx, status_index_key(tx, document)?, identity.clone())?;
    database.entity_put(tx, conversation_index_key(tx, document)?, identity.clone())?;
    if text_field(document, "status")? == "active" {
        database.entity_put(tx, global_active_index_key(tx, document)?, identity)?;
    }
    Ok(())
}

fn delete_indexes(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    document: &Map<String, Value>,
) -> io::Result<()> {
    database.entity_delete(tx, status_index_key(tx, document)?)?;
    database.entity_delete(tx, conversation_index_key(tx, document)?)?;
    if text_field(document, "status")? == "active" {
        database.entity_delete(tx, global_active_index_key(tx, document)?)?;
    }
    Ok(())
}

fn adjust_active_count(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    was_active: bool,
    is_active: bool,
) -> io::Result<()> {
    if was_active == is_active {
        return Ok(());
    }
    let current = read_count(database, tx, TIMER_ACTIVE_COUNT_NAMESPACE)?;
    let next = if is_active {
        current.checked_add(1)
    } else {
        current.checked_sub(1)
    }
    .ok_or_else(|| invalid_data("timer active count underflow or overflow"))?;
    write_count(database, tx, TIMER_ACTIVE_COUNT_NAMESPACE, next)
}

fn poll_prefix(conv_id: &str, timer_id: &str) -> io::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(conv_id.len() + timer_id.len() + 4);
    raw.extend_from_slice(
        &u16::try_from(conv_id.len())
            .map_err(|_| invalid_input("timer conversation ID is too long"))?
            .to_be_bytes(),
    );
    raw.extend_from_slice(conv_id.as_bytes());
    raw.extend_from_slice(
        &u16::try_from(timer_id.len())
            .map_err(|_| invalid_input("timer ID is too long"))?
            .to_be_bytes(),
    );
    raw.extend_from_slice(timer_id.as_bytes());
    Ok(raw)
}

fn poll_document_key(
    tx: &AuthorityTransaction,
    conv_id: &str,
    timer_id: &str,
    poll_number: u64,
) -> io::Result<EntityKey> {
    let mut raw = poll_prefix(conv_id, timer_id)?;
    raw.extend_from_slice(&poll_number.to_be_bytes());
    owner_key(tx, TIMER_POLL_DOCUMENT_NAMESPACE, &raw)
}

fn poll_time_key(
    tx: &AuthorityTransaction,
    conv_id: &str,
    timer_id: &str,
    poll_time: &str,
    poll_number: u64,
) -> io::Result<EntityKey> {
    let mut raw = poll_prefix(conv_id, timer_id)?;
    descending_text(&mut raw, poll_time);
    raw.extend_from_slice(&(!poll_number).to_be_bytes());
    owner_key(tx, TIMER_POLL_TIME_INDEX_NAMESPACE, &raw)
}

fn poll_claim_key(
    tx: &AuthorityTransaction,
    conv_id: &str,
    timer_id: &str,
    poll_id: &str,
) -> io::Result<EntityKey> {
    let mut raw = poll_prefix(conv_id, timer_id)?;
    raw.extend_from_slice(poll_id.as_bytes());
    owner_key(tx, TIMER_POLL_ID_CLAIM_NAMESPACE, &raw)
}

fn poll_range(
    tx: &AuthorityTransaction,
    namespace: &str,
    conv_id: &str,
    timer_id: &str,
) -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(
        tx.tenant_id(),
        tx.owner_user_id(),
        namespace,
        &poll_prefix(conv_id, timer_id)?,
    )
}

fn next_poll_number(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
) -> io::Result<u64> {
    let key = global_key(tx, TIMER_POLL_SEQUENCE_NAMESPACE, POLL_SEQUENCE_KEY)?;
    let current = match database.entity_get(tx, &key)? {
        None => 0,
        Some(raw) if raw.len() == 8 => u64::from_le_bytes(raw.try_into().expect("length checked")),
        Some(_) => return Err(invalid_data("timer poll sequence is malformed")),
    };
    let next = current
        .checked_add(1)
        .ok_or_else(|| invalid_data("timer poll sequence overflows"))?;
    database.entity_put(tx, key, next.to_le_bytes().to_vec())?;
    Ok(next)
}

enum PollAppend {
    Inserted(u64),
    Duplicate(u64),
    /// The watcher already settled (triggered, cancelled, retired): a poll
    /// that finishes afterwards must not overwrite its receipt or budget.
    Settled(String),
}

fn append_poll(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    poll: &Map<String, Value>,
    require_active: bool,
) -> io::Result<PollAppend> {
    let Some(timer) = read_document(database, tx, timer_id)? else {
        return Err(io::Error::new(io::ErrorKind::NotFound, "timer not found"));
    };
    let conv_id = text_field(&timer, "conv_id")?;
    let poll_id = text_field(poll, "poll_id")?;
    if !poll_id.is_empty() {
        let claim = poll_claim_key(tx, conv_id, timer_id, poll_id)?;
        if let Some(raw) = database.entity_get(tx, &claim)? {
            if raw.len() != 8 {
                return Err(invalid_data("timer poll ID claim is malformed"));
            }
            return Ok(PollAppend::Duplicate(u64::from_le_bytes(
                raw.try_into().expect("length checked"),
            )));
        }
    }
    let status = text_field(&timer, "status")?;
    if require_active && status != "active" {
        return Ok(PollAppend::Settled(status.to_owned()));
    }
    let poll_number = next_poll_number(database, tx)?;
    let mut document = poll.clone();
    document.insert("id".to_owned(), json!(poll_number));
    document.insert("timer_id".to_owned(), json!(timer_id));
    let encoded =
        serde_json::to_vec(&document).map_err(|_| invalid_input("timer poll cannot be encoded"))?;
    if encoded.len() > MAX_TIMER_POLL_DOCUMENT_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "timer poll document exceeds its bound",
        ));
    }
    database.entity_put(
        tx,
        poll_document_key(tx, conv_id, timer_id, poll_number)?,
        encoded,
    )?;
    database.entity_put(
        tx,
        poll_time_key(
            tx,
            conv_id,
            timer_id,
            text_field(&document, "poll_time")?,
            poll_number,
        )?,
        poll_number.to_le_bytes().to_vec(),
    )?;
    if !poll_id.is_empty() {
        database.entity_put(
            tx,
            poll_claim_key(tx, conv_id, timer_id, poll_id)?,
            poll_number.to_le_bytes().to_vec(),
        )?;
    }
    Ok(PollAppend::Inserted(poll_number))
}

/// Progress advances only an active watcher.
struct ProgressUpdate<'a> {
    poll_time: &'a str,
    decision: &'a str,
    reason: &'a str,
    updated_at_ms: u64,
}

fn update_progress(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    update: ProgressUpdate<'_>,
) -> io::Result<bool> {
    let Some(mut document) = read_document(database, tx, timer_id)? else {
        return Ok(false);
    };
    if text_field(&document, "status")? != "active" {
        return Ok(false);
    }
    let count = document["poll_count"]
        .as_i64()
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| invalid_data("timer poll count overflows"))?;
    document.insert("poll_count".to_owned(), json!(count));
    document.insert("last_poll_at".to_owned(), json!(update.poll_time));
    document.insert("last_poll_decision".to_owned(), json!(update.decision));
    document.insert("last_poll_reason".to_owned(), json!(update.reason));
    document.insert("updated_at".to_owned(), json!(update.poll_time));
    put_document(
        database,
        tx,
        timer_id,
        &document,
        update.updated_at_ms,
        None,
    )?;
    tx.note_worker_queue_change();
    Ok(true)
}

#[derive(Clone, Copy, Debug)]
pub enum ModelPollAuthority {
    Live,
    Recovered,
}

#[derive(Clone, Debug)]
pub enum Request {
    Create {
        timer_id: String,
        document: Map<String, Value>,
        updated_at_ms: u64,
    },
    CreateLiteral {
        creation: tofu_contracts::timer_management::LiteralTimerCreation,
        document: Map<String, Value>,
        updated_at_ms: u64,
    },
    Get {
        timer_id: String,
        creator_evidence: bool,
    },
    List {
        limit: usize,
    },
    ListActivePage {
        limit: usize,
        before: Option<(String, String)>,
    },
    AdmitEvaluation {
        timer_id: String,
        admission: tofu_contracts::timer_management::EvaluationAdmission,
        updated_at_ms: u64,
    },
    ModelTransport {
        timer_id: String,
        request: tofu_contracts::timer_management::ModelTransportRequest,
        updated_at_ms: u64,
    },
    ReadModelObservation {
        timer_id: String,
        request: tofu_contracts::timer_management::ModelTransportRequest,
    },
    LiteralCheck {
        timer_id: String,
        request: tofu_contracts::timer_management::LiteralCheck,
        workspace: Option<tofu_contracts::timer_management::WorkspaceFileCheck>,
        updated_at_ms: u64,
    },
    PaidCheck {
        timer_id: String,
        request: tofu_contracts::timer_management::PaidTimerCheck,
        updated_at_ms: u64,
    },
    RecoverPaidCheck {
        timer_id: String,
        request: tofu_contracts::timer_management::PaidTimerRecovery,
        updated_at_ms: u64,
    },
    History,
    ActiveListAll {
        limit: usize,
    },
    ActiveCount,
    Cancel {
        timer_id: String,
        now: String,
        updated_at_ms: u64,
    },
    Update {
        timer_id: String,
        updates: Map<String, Value>,
        expected_status: Option<String>,
        updated_at_ms: u64,
    },
    Deliver {
        timer_id: String,
        config: Map<String, Value>,
        only_if_ready: bool,
        expected_revision: Option<u64>,
        now: String,
        updated_at_ms: u64,
    },
    PollAppend {
        timer_id: String,
        poll: Map<String, Value>,
    },
    PollCommit {
        timer_id: String,
        poll: Map<String, Value>,
        evaluation: Option<tofu_contracts::timer_management::EvaluationAdmission>,
        settled_model: Option<ModelPollAuthority>,
        updated_at_ms: u64,
    },
    Progress {
        timer_id: String,
        poll_time: String,
        decision: String,
        reason: String,
        updated_at_ms: u64,
    },
    PollLog {
        timer_id: String,
        limit: usize,
    },
}

impl Request {
    pub(crate) fn mutates_state(&self) -> bool {
        matches!(
            self,
            Self::Create { .. }
                | Self::CreateLiteral { .. }
                | Self::Cancel { .. }
                | Self::Update { .. }
                | Self::Deliver { .. }
                | Self::AdmitEvaluation { .. }
                | Self::ModelTransport { .. }
                | Self::LiteralCheck { .. }
                | Self::PaidCheck { .. }
                | Self::RecoverPaidCheck { .. }
                | Self::PollAppend { .. }
                | Self::PollCommit { .. }
                | Self::Progress { .. }
        )
    }

    pub(crate) fn validate(&self, owner: u64) -> io::Result<usize> {
        let size = match self {
            Self::Create {
                timer_id,
                document,
                updated_at_ms,
            } => {
                if *updated_at_ms == 0 {
                    return Err(invalid_input("timer timestamp is zero"));
                }
                validate_document(document, owner, timer_id)?;
                timer_id.len() + serde_json::to_vec(document).map_or(0, |raw| raw.len())
            }
            Self::CreateLiteral {
                creation,
                document,
                updated_at_ms,
            } if *updated_at_ms > 0 && creation.valid() => {
                validate_document(document, owner, &creation.timer_id)?;
                serde_json::to_vec(creation).map_or(0, |raw| raw.len())
                    + serde_json::to_vec(document).map_or(0, |raw| raw.len())
            }
            Self::Get { timer_id, .. } => timer_id.len(),
            Self::AdmitEvaluation {
                timer_id,
                admission,
                ..
            } if admission.valid() => timer_id.len() + admission.worker_claim.worker_id.len(),
            Self::ModelTransport {
                timer_id,
                request,
                updated_at_ms,
            } if *updated_at_ms != 0
                && request.action
                    != tofu_contracts::timer_management::ModelTransportAction::RecoverObservation
                && request.valid(owner, timer_id) =>
            {
                timer_id.len() + request.evaluation.worker_claim.worker_id.len()
            }
            Self::ReadModelObservation { timer_id, request }
                if request.action
                    == tofu_contracts::timer_management::ModelTransportAction::RecoverObservation
                    && request.valid(owner, timer_id) =>
            {
                timer_id.len() + request.evaluation.worker_claim.worker_id.len()
            }
            Self::LiteralCheck {
                timer_id,
                request,
                workspace,
                updated_at_ms,
            } if request.valid()
                && *updated_at_ms != 0
                && workspace
                    .as_ref()
                    .is_none_or(|proof| !request.due && proof.valid()) =>
            {
                timer_id.len()
                    + request.now.len()
                    + request.worker_id.len()
                    + workspace.as_ref().map_or(0, |proof| {
                        proof.condition_command.len() + proof.creator_evidence.to_string().len()
                    })
            }
            Self::PaidCheck {
                timer_id,
                request,
                updated_at_ms,
            } if request.valid(owner, timer_id) && *updated_at_ms != 0 => {
                timer_id.len() + request.instruction.len() + request.worker_id.len()
            }
            Self::RecoverPaidCheck {
                timer_id,
                request,
                updated_at_ms,
            } if request.valid() && *updated_at_ms != 0 => timer_id.len() + request.wallet.len(),
            Self::Cancel {
                timer_id,
                now,
                updated_at_ms,
            } if now.chars().count() <= 64 && *updated_at_ms > 0 => timer_id.len() + now.len(),
            Self::List { limit } if (1..=MAX_TIMER_LIST_ROWS).contains(limit) => 0,
            Self::ListActivePage { limit, before } if (1..=MAX_TIMER_LIST_ROWS).contains(limit) => {
                match before {
                    None => 0,
                    Some((created_at, id)) if valid_timer_id(id) => created_at.len() + id.len(),
                    Some(_) => return Err(invalid_input("timer recovery cursor is malformed")),
                }
            }
            Self::ActiveListAll { limit } if (0..=MAX_TIMER_GLOBAL_ACTIVE_ROWS).contains(limit) => {
                0
            }
            Self::History | Self::ActiveCount => 0,
            Self::Update {
                timer_id,
                updates,
                expected_status,
                updated_at_ms,
            } if !updates.is_empty()
                && *updated_at_ms > 0
                && expected_status
                    .as_ref()
                    .is_none_or(|value| value.chars().count() <= 32) =>
            {
                timer_id.len() + serde_json::to_vec(updates).map_or(0, |raw| raw.len())
            }
            Self::Deliver {
                timer_id,
                config,
                now,
                updated_at_ms,
                ..
            } if !now.is_empty() && now.chars().count() <= 64 && *updated_at_ms > 0 => {
                timer_id.len() + now.len() + serde_json::to_vec(config).map_or(0, |raw| raw.len())
            }
            Self::PollAppend { timer_id, poll } if valid_poll_document(poll, false) => {
                timer_id.len() + serde_json::to_vec(poll).map_or(0, |raw| raw.len())
            }
            Self::PollCommit {
                timer_id,
                poll,
                evaluation,
                updated_at_ms,
                ..
            } if valid_poll_document(poll, true)
                && *updated_at_ms > 0
                && evaluation.as_ref().is_none_or(|admission| {
                    admission.valid()
                        && tofu_contracts::timer_management::evaluation_poll_id(
                            timer_id,
                            admission.poll_count,
                        )
                        .as_deref()
                            == poll["poll_id"].as_str()
                }) =>
            {
                timer_id.len()
                    + serde_json::to_vec(poll).map_or(0, |raw| raw.len())
                    + evaluation
                        .as_ref()
                        .map_or(0, |value| value.worker_claim.worker_id.len())
            }
            Self::Progress {
                timer_id,
                poll_time,
                decision,
                reason,
                updated_at_ms,
            } if !poll_time.is_empty()
                && poll_time.chars().count() <= 64
                && decision.chars().count() <= 128
                && reason.chars().count() <= 500
                && *updated_at_ms > 0 =>
            {
                timer_id.len() + poll_time.len() + decision.len() + reason.len()
            }
            Self::PollLog { timer_id, limit } if (1..=MAX_TIMER_POLL_ROWS).contains(limit) => {
                timer_id.len()
            }
            _ => return Err(invalid_input("invalid timer request")),
        };
        if size > MAX_LEGACY_DOCUMENT_BYTES || self.timer_id().is_some_and(|id| !valid_timer_id(id))
        {
            return Err(invalid_input("timer request exceeds its bound"));
        }
        Ok(size)
    }

    fn timer_id(&self) -> Option<&str> {
        match self {
            Self::CreateLiteral { creation, .. } => Some(&creation.timer_id),
            Self::Create { timer_id, .. }
            | Self::Get { timer_id, .. }
            | Self::Cancel { timer_id, .. }
            | Self::Update { timer_id, .. }
            | Self::Deliver { timer_id, .. }
            | Self::AdmitEvaluation { timer_id, .. }
            | Self::ModelTransport { timer_id, .. }
            | Self::ReadModelObservation { timer_id, .. }
            | Self::LiteralCheck { timer_id, .. }
            | Self::PaidCheck { timer_id, .. }
            | Self::RecoverPaidCheck { timer_id, .. }
            | Self::PollAppend { timer_id, .. }
            | Self::PollCommit { timer_id, .. }
            | Self::Progress { timer_id, .. }
            | Self::PollLog { timer_id, .. } => Some(timer_id),
            _ => None,
        }
    }
}

fn valid_poll_document(poll: &Map<String, Value>, require_time: bool) -> bool {
    poll.get("poll_time")
        .and_then(Value::as_str)
        .is_some_and(|value| (!require_time || !value.is_empty()) && value.chars().count() <= 64)
        && poll
            .get("poll_id")
            .and_then(Value::as_str)
            .is_some_and(|value| value.chars().count() <= 80)
        && serde_json::to_vec(poll).is_ok_and(|raw| raw.len() <= MAX_TIMER_POLL_DOCUMENT_BYTES)
}

#[allow(clippy::too_many_arguments)]
fn deliver(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    config: &Map<String, Value>,
    expected_revision: Option<u64>,
    only_if_ready: bool,
    now: &str,
    at_ms: u64,
) -> io::Result<Value> {
    let Some(mut timer) = read_document(database, tx, timer_id)? else {
        return Ok(json!({"outcome":"missing"}));
    };
    let status = text_field(&timer, "status")?;
    if status != "active" {
        return Ok(json!({"outcome":"inactive","status":status}));
    }
    if only_if_ready && timer.get("last_poll_decision").and_then(Value::as_str) != Some("ready") {
        return Ok(json!({"outcome":"not_ready"}));
    }
    let conversation = text_field(&timer, "conv_id")?;
    let mode = config
        .get("planMode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if mode {
        return Ok(json!({"outcome":"busy"}));
    }
    let command = format!("timer:{timer_id}");
    let text = format!(
        "⏱️ **[Timer Watcher Triggered — {timer_id}]**\n\n{}",
        text_field(&timer, "continuation_message")?
    );
    let (outcome, task) = if !crate::conversation_header::active_exists(database, tx, conversation)?
    {
        ("target_missing", Value::Null)
    } else {
        if crate::turn::lane_has_live_attempt(database, tx, conversation, "main")? {
            return Ok(json!({"outcome":"busy"}));
        }
        if config
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Ok(json!({"outcome":"model_missing"}));
        }
        let id = || uuid::Uuid::new_v4().to_string();
        let pair = crate::turn::CreatePairRequest {
            automation_agent: None,
            require_new_conversation: false,
            project_birth: None,
            dispatch_worker: true,
            dispatch_principal: None,
            conversation_id: conversation.to_owned(),
            command_id: command.clone(),
            dispatch_mode: "conversation_executor".into(),
            lane_id: "main".into(),
            input_actor: "human".into(),
            output_actor: "assistant".into(),
            input_projection: Map::from_iter([
                ("content".into(), json!(text)),
                ("timestamp".into(), json!(now)),
                ("_timer".into(), json!(true)),
                ("_timerId".into(), json!(timer_id)),
            ]),
            input_presentation_id: format!("{command}:input"),
            output_presentation_id: format!("{command}:output"),
            input_kind: "input".into(),
            output_kind: "timer_reply".into(),
            run_id: String::new(),
            config: config.clone(),
            parent_turn_id: None,
            require_lane_idle: true,
            require_parent_is_lane_tail: false,
            expected_parent_projection_revision: None,
            expected_conversation_revision: expected_revision,
            require_parent_not_stopped: false,
            reject_if_human_queued: false,
            input_turn_id: id(),
            output_turn_id: id(),
            input_attempt_id: None,
            output_attempt_id: id(),
            queue_binding: None,
            created_at_ms: at_ms,
            committed_at_ms: at_ms,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: false,
                title: String::new(),
                settings_json: b"{}".to_vec(),
                created_at_ms: at_ms,
            },
        };
        let result = crate::turn::create_pair(database, tx, &pair)?;
        let result: Value = serde_json::from_slice(&result)
            .map_err(|_| invalid_data("timer Turn receipt cannot be decoded"))?;
        if result["aborted"] == true {
            return Ok(json!({"outcome":"busy"}));
        }
        let task = result["attempt"]["taskId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| invalid_data("timer Turn has no bound worker"))?;
        ("started", json!(task))
    };

    let reason = only_if_ready.then(|| {
        timer
            .get("last_poll_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    });
    delete_indexes(database, tx, &timer)?;
    timer.insert("updated_at".into(), json!(now));
    if outcome == "target_missing" {
        timer.insert("status".into(), json!("failed"));
        timer.insert("last_poll_decision".into(), json!("dispatch_failed"));
        timer.insert(
            "last_poll_reason".into(),
            json!("target conversation no longer exists"),
        );
    } else {
        timer.insert("status".into(), json!("triggered"));
        timer.insert("triggered_at".into(), json!(now));
        timer.insert("last_poll_decision".into(), json!(outcome));
        if !task.is_null() {
            timer.insert("execution_task_id".into(), task.clone());
        }
    }
    put_document(database, tx, timer_id, &timer, at_ms, None)?;
    write_indexes(database, tx, &timer)?;
    adjust_active_count(database, tx, true, false)?;
    let mut result = json!({"outcome":outcome,"execution_task_id":task});
    if let Some(reason) = reason {
        result["reason"] = json!(reason);
    }
    Ok(result)
}

pub(crate) fn execute(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    match request {
        Request::CreateLiteral {
            creation,
            document,
            updated_at_ms,
        } => {
            use tofu_contracts::timer_management::{
                permits_literal_conversation, permits_literal_creation,
            };
            let task_id = creation.task_id();
            let proof = crate::worker_job::PublicationClaim::parse(Some(&creation.worker_claim))?;
            crate::worker_job::require_conversation_publication_claim(
                database,
                tx,
                &creation.attempt_id,
                &task_id,
                proof.as_ref(),
                false,
                false,
            )?;
            let refused = || {
                crate::semantic_executor::conflict_fence(
                    "Timer creation requires the current owner conversation attempt",
                )
            };
            let config = crate::turn::current_main_attempt_config(
                database,
                tx,
                &creation.conversation_id,
                &creation.turn_id,
                &creation.attempt_id,
                &task_id,
                Some("conversation_executor"),
            )?
            .ok_or_else(refused)?;
            let (_, settings) =
                crate::conversation_header::sync_header(database, tx, &creation.conversation_id)?
                    .ok_or_else(refused)?;
            let settings = Value::Object(settings);
            if !permits_literal_creation(&config)
                || !permits_literal_conversation(&creation.conversation_id, &settings)
            {
                return Err(refused());
            }
            let tenant = tx.tenant_id().to_string();
            let evidence = permits_timer_creator_evidence(&creation.conversation_id, &settings)
                .then(|| creation.creator_evidence(tx.owner_user_id(), Some(&tenant), &config))
                .flatten();
            if tofu_contracts::timer_management::workspace_file_path(
                &creation.arguments.condition_command,
            )
            .is_some()
                && evidence.is_none()
            {
                return Err(refused());
            }
            let receipt = execute(
                database,
                tx,
                &Request::Create {
                    timer_id: creation.timer_id.clone(),
                    document: document.clone(),
                    updated_at_ms: *updated_at_ms,
                },
            )?;
            if let Some(evidence) = evidence {
                let key = owner_key(tx, CREATOR_EVIDENCE_NAMESPACE, creation.timer_id.as_bytes())?;
                database.entity_put(tx, key, serde_json::to_vec(&evidence)?)?;
            }
            Ok(receipt)
        }
        Request::Create {
            timer_id,
            document,
            updated_at_ms,
        } => {
            if database
                .entity_get(tx, &id_claim_key(tx, timer_id)?)?
                .is_some()
            {
                return Err(conflict("timer already exists"));
            }
            let total = read_count(database, tx, TIMER_TOTAL_COUNT_NAMESPACE)?;
            let active = read_count(database, tx, TIMER_ACTIVE_COUNT_NAMESPACE)?;
            let next_total = total
                .checked_add(1)
                .ok_or_else(|| invalid_data("timer total count overflow"))?;
            let next_active = active
                .checked_add(1)
                .ok_or_else(|| invalid_data("timer active count overflow"))?;
            put_document(database, tx, timer_id, document, *updated_at_ms, Some(0))?;
            write_indexes(database, tx, document)?;
            database.entity_put(tx, id_claim_key(tx, timer_id)?, identity_value(document)?)?;
            write_count(database, tx, TIMER_TOTAL_COUNT_NAMESPACE, next_total)?;
            write_count(database, tx, TIMER_ACTIVE_COUNT_NAMESPACE, next_active)?;
            tx.note_worker_queue_change();
            Ok(Some(
                serde_json::to_vec(&json!({"applied":true,"timer":document}))
                    .map_err(|_| invalid_data("timer create response cannot be encoded"))?,
            ))
        }
        Request::Get {
            timer_id,
            creator_evidence,
        } => read_document(database, tx, timer_id)?
            .map(|mut document| {
                if *creator_evidence && document["status"] == "active" {
                    if let Some(evidence) =
                        current_creator_evidence(database, tx, timer_id, &document)?
                    {
                        document.insert("creator_evidence".to_owned(), evidence);
                    }
                }
                serde_json::to_vec(&document)
                    .map_err(|_| invalid_data("timer get response cannot be encoded"))
            })
            .transpose(),
        Request::ReadModelObservation { request, .. } => {
            model_transport::recover(database, tx, request)
        }
        Request::AdmitEvaluation {
            timer_id,
            admission,
            updated_at_ms,
        } => {
            let outcome = match read_document(database, tx, timer_id)? {
                None => "missing",
                Some(timer) => {
                    let timer = Value::Object(timer);
                    let refusal = tofu_contracts::timer_management::evaluation_refusal(
                        &timer,
                        admission.poll_count,
                    );
                    if refusal.is_none() {
                        if let Some(payer) = &admission.payer {
                            use tofu_contracts::timer_management::model_check_instruction;
                            let owner = tx.owner_user_id();
                            if model_check_instruction(&timer).is_none()
                                || !payer.matches(owner, timer_id, admission.poll_count)
                                || !crate::tenant_user::account_is_active_owner(
                                    database,
                                    tx,
                                    &payer.wallet,
                                    owner,
                                )?
                            {
                                return Err(io::Error::new(
                                    io::ErrorKind::PermissionDenied,
                                    "Model check requires the exact active owner payer",
                                ));
                            }
                            if let Some(price) = &payer.price {
                                return admit_priced_evaluation(
                                    database,
                                    tx,
                                    timer_id,
                                    admission,
                                    payer,
                                    price,
                                    *updated_at_ms,
                                );
                            }
                        }
                    }
                    match refusal {
                        Some(outcome) => outcome,
                        None if crate::worker_job::admit_timer_evaluation(
                            database, tx, timer_id, admission,
                        )? =>
                        {
                            "admitted"
                        }
                        None => "already_admitted",
                    }
                }
            };
            Ok(Some(
                serde_json::to_vec(&json!({"outcome":outcome}))
                    .map_err(|_| invalid_data("timer admit outcome cannot be encoded"))?,
            ))
        }
        Request::ModelTransport {
            timer_id,
            request,
            updated_at_ms,
        } => model_transport::execute(database, tx, timer_id, request, *updated_at_ms),
        Request::PaidCheck {
            timer_id,
            request,
            updated_at_ms,
        } => start_paid_check(database, tx, timer_id, request, *updated_at_ms),
        Request::RecoverPaidCheck {
            timer_id,
            request,
            updated_at_ms,
        } => model_transport::recover_paid_check(database, tx, timer_id, request, *updated_at_ms),
        Request::LiteralCheck {
            timer_id,
            request,
            workspace,
            updated_at_ms,
        } => {
            use tofu_contracts::timer_management::{
                evaluation_poll_id, evaluation_refusal, literal_condition, literal_due_at,
                literal_result, workspace_file_condition, workspace_file_result,
            };
            let response = |outcome: &str| {
                serde_json::to_vec(&json!({"outcome":outcome}))
                    .map(Some)
                    .map_err(|_| invalid_data("timer literal check outcome cannot be encoded"))
            };
            let Some(timer_map) = read_document(database, tx, timer_id)? else {
                return response("missing");
            };
            let timer = Value::Object(timer_map.clone());
            if let Some(outcome) = evaluation_refusal(&timer, request.poll_count) {
                return Ok(Some(
                    serde_json::to_vec(&json!({
                        "outcome":outcome,"poll_count":timer["poll_count"],
                    }))
                    .map_err(|_| invalid_data("timer refusal outcome cannot be encoded"))?,
                ));
            }
            let (ready, (decision, reason)) = if let Some(proof) = workspace {
                if workspace_file_condition(&timer).is_none()
                    || timer["condition_command"] != proof.condition_command
                    || current_creator_evidence(database, tx, timer_id, &timer_map)?.as_ref()
                        != Some(&proof.creator_evidence)
                {
                    return response("unsupported");
                }
                (proof.ready, workspace_file_result(proof.ready))
            } else if let Some(ready) = literal_condition(&timer) {
                (ready, literal_result(ready))
            } else {
                return response("unsupported");
            };
            if request.due && literal_due_at(&timer).is_none_or(|due| due > *updated_at_ms) {
                return response("not_due");
            }
            let evaluation = crate::worker_job::start_timer_check(
                database,
                tx,
                timer_id,
                request.poll_count,
                &request.worker_id,
                None,
                *updated_at_ms,
            )?;
            let poll_time = if request.due {
                tofu_contracts::utc::format_timestamp_millis(*updated_at_ms)
            } else {
                request.now.clone()
            };
            let mut payload_map = Map::new();
            payload_map.insert("poll_time".into(), json!(poll_time));
            payload_map.insert(
                "poll_id".into(),
                json!(evaluation_poll_id(timer_id, request.poll_count)),
            );
            payload_map.insert("decision".into(), json!(decision));
            payload_map.insert("reason".into(), json!(reason));
            payload_map.insert("tier".into(), json!("code"));
            payload_map.insert("predicate_matched".into(), json!(i64::from(ready)));
            let poll = crate::semantic_executor::timer_poll_document(&payload_map)
                .map_err(|_| invalid_input("Invalid literal timer poll"))?;
            execute(
                database,
                tx,
                &Request::PollCommit {
                    timer_id: timer_id.clone(),
                    poll,
                    evaluation: Some(evaluation),
                    settled_model: None,
                    updated_at_ms: *updated_at_ms,
                },
            )?;
            Ok(Some(
                serde_json::to_vec(&json!({
                    "outcome":decision,"reason":reason,"poll_count":request.poll_count + 1,
                }))
                .map_err(|_| invalid_data("timer literal result cannot be encoded"))?,
            ))
        }
        Request::List { limit } => {
            let (start, end) = namespace_range(tx, TIMER_STATUS_CREATED_INDEX_NAMESPACE)?;
            let rows = database.entity_scan(tx, &start, &end, *limit)?;
            encode_documents(database, tx, rows.into_iter(), None, false, false)
        }
        Request::ListActivePage { limit, before } => {
            let (start, end) = EntityKey::prefix_range(
                tx.tenant_id(),
                tx.owner_user_id(),
                TIMER_STATUS_CREATED_INDEX_NAMESPACE,
                &[0],
            )?;
            let start = match before {
                Some((created_at, id)) => {
                    status_index_position(tx, 0, created_at, id)?
                        .exact_range()?
                        .1
                }
                None => start,
            };
            let rows = database.entity_scan(tx, &start, &end, *limit)?;
            encode_documents(database, tx, rows.into_iter(), Some("active"), false, true)
        }
        Request::History => Ok(Some(
            serde_json::to_vec(&(read_count(database, tx, TIMER_TOTAL_COUNT_NAMESPACE)? > 0))
                .map_err(|_| invalid_data("timer history flag cannot be encoded"))?,
        )),
        Request::ActiveCount => Ok(Some(
            serde_json::to_vec(&read_count(database, tx, TIMER_ACTIVE_COUNT_NAMESPACE)?)
                .map_err(|_| invalid_data("timer active count cannot be encoded"))?,
        )),
        Request::ActiveListAll { limit } => {
            let (start, end) =
                global_namespace_range(tx, TIMER_GLOBAL_ACTIVE_CREATED_INDEX_NAMESPACE)?;
            let rows = scan_rows_paged(database, tx, start, &end, *limit)?;
            encode_documents(database, tx, rows.into_iter(), Some("active"), true, false)
        }
        Request::Cancel {
            timer_id,
            now,
            updated_at_ms,
        } => {
            let Some(mut document) = read_document(database, tx, timer_id)? else {
                return Ok(Some(br#"{"changed":false}"#.to_vec()));
            };
            if text_field(&document, "status")? != "active" {
                return Ok(Some(br#"{"changed":false}"#.to_vec()));
            }
            if let Some(count) = document["poll_count"].as_i64() {
                crate::worker_job::request_timer_evaluation_cancel(
                    database,
                    tx,
                    timer_id,
                    count,
                    *updated_at_ms,
                )?;
            }
            delete_indexes(database, tx, &document)?;
            document.insert("status".to_owned(), json!("cancelled"));
            document.insert("cancelled_at".to_owned(), json!(now));
            document.insert("updated_at".to_owned(), json!(now));
            put_document(database, tx, timer_id, &document, *updated_at_ms, None)?;
            write_indexes(database, tx, &document)?;
            adjust_active_count(database, tx, true, false)?;
            tx.note_worker_queue_change();
            Ok(Some(br#"{"changed":true}"#.to_vec()))
        }
        Request::Update {
            timer_id,
            updates,
            expected_status,
            updated_at_ms,
        } => {
            let Some(mut document) = read_document(database, tx, timer_id)? else {
                return Ok(Some(br#"{"changed":false}"#.to_vec()));
            };
            if expected_status
                .as_ref()
                .is_some_and(|expected| document["status"] != *expected)
            {
                return Ok(Some(br#"{"changed":false}"#.to_vec()));
            }
            let was_active = text_field(&document, "status")? == "active";
            delete_indexes(database, tx, &document)?;
            for (field, value) in updates {
                document.insert(field.clone(), value.clone());
            }
            let is_active = text_field(&document, "status")? == "active";
            put_document(database, tx, timer_id, &document, *updated_at_ms, None)?;
            write_indexes(database, tx, &document)?;
            adjust_active_count(database, tx, was_active, is_active)?;
            Ok(Some(br#"{"changed":true}"#.to_vec()))
        }
        Request::Deliver {
            timer_id,
            config,
            expected_revision,
            only_if_ready,
            now,
            updated_at_ms,
        } => {
            let value = deliver(
                database,
                tx,
                timer_id,
                config,
                *expected_revision,
                *only_if_ready,
                now,
                *updated_at_ms,
            )?;
            Ok(Some(serde_json::to_vec(&value).map_err(|_| {
                invalid_data("timer delivery response cannot be encoded")
            })?))
        }
        Request::PollAppend { timer_id, poll } => {
            let response = match append_poll(database, tx, timer_id, poll, false)? {
                PollAppend::Inserted(id) => json!({"inserted":true,"id":id}),
                PollAppend::Duplicate(id) => json!({"inserted":false,"id":id}),
                PollAppend::Settled(_) => {
                    return Err(invalid_data(
                        "unguarded timer poll append reported a status",
                    ))
                }
            };
            Ok(Some(serde_json::to_vec(&response).map_err(|_| {
                invalid_data("timer poll response cannot be encoded")
            })?))
        }
        Request::PollCommit {
            timer_id,
            poll,
            evaluation,
            settled_model,
            updated_at_ms,
        } => {
            let timer = read_document(database, tx, timer_id)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "timer not found"))?;
            if let Some(admission) = evaluation {
                if admission.payer.is_some() && settled_model.is_none() {
                    return Err(invalid_input(
                        "Paid timer results require a settled provider receipt",
                    ));
                }
                if tofu_contracts::timer_management::evaluation_refusal(
                    &Value::Object(timer),
                    admission.poll_count,
                )
                .is_some()
                {
                    return Err(conflict("Timer evaluation frontier changed"));
                }
            } else if timer["status"] == "active" {
                if let Some(count) = timer["poll_count"].as_i64() {
                    if crate::worker_job::timer_evaluation_admitted(database, tx, timer_id, count)?
                    {
                        return Err(conflict(
                            "The admitted timer evaluation requires its Worker claim",
                        ));
                    }
                }
            }
            let response = match append_poll(database, tx, timer_id, poll, true)? {
                PollAppend::Inserted(id) => {
                    let advanced = update_progress(
                        database,
                        tx,
                        timer_id,
                        ProgressUpdate {
                            poll_time: text_field(poll, "poll_time")?,
                            decision: text_field(poll, "decision")?,
                            reason: text_field(poll, "reason")?,
                            updated_at_ms: *updated_at_ms,
                        },
                    )?;
                    json!({"inserted":true,"id":id,"advanced":advanced})
                }
                PollAppend::Duplicate(id) => {
                    json!({"inserted":false,"id":id,"advanced":false})
                }
                PollAppend::Settled(status) => {
                    json!({"inserted":false,"id":null,"advanced":false,"status":status})
                }
            };
            if let Some(admission) = evaluation {
                if response["advanced"] != true {
                    return Err(conflict("Timer evaluation did not publish a new poll"));
                }
                let poll_id = text_field(poll, "poll_id")?;
                if matches!(settled_model, Some(ModelPollAuthority::Recovered)) {
                    crate::worker_job::retire_recovered_timer(
                        database,
                        tx,
                        timer_id,
                        admission,
                        Some(poll_id),
                        *updated_at_ms,
                    )?;
                } else {
                    crate::worker_job::settle_timer_evaluation(
                        database,
                        tx,
                        timer_id,
                        admission,
                        poll_id,
                        *updated_at_ms,
                    )?;
                }
            }
            Ok(Some(serde_json::to_vec(&response).map_err(|_| {
                invalid_data("timer poll response cannot be encoded")
            })?))
        }
        Request::Progress {
            timer_id,
            poll_time,
            decision,
            reason,
            updated_at_ms,
        } => Ok(Some(
            serde_json::to_vec(
                &json!({"changed":update_progress(database, tx, timer_id, ProgressUpdate {
            poll_time,
            decision,
            reason,
            updated_at_ms: *updated_at_ms,
        })?}),
            )
            .map_err(|_| invalid_data("timer progress response cannot be encoded"))?,
        )),
        Request::PollLog { timer_id, limit } => {
            let Some(timer) = read_document(database, tx, timer_id)? else {
                return Ok(Some(b"[]".to_vec()));
            };
            let conv_id = text_field(&timer, "conv_id")?;
            let (start, end) = poll_range(tx, TIMER_POLL_TIME_INDEX_NAMESPACE, conv_id, timer_id)?;
            let rows = database.entity_scan(tx, &start, &end, *limit)?;
            let mut documents = Vec::with_capacity(rows.len());
            for (_, raw) in rows {
                if raw.len() != 8 {
                    return Err(invalid_data("timer poll index is malformed"));
                }
                let id = u64::from_le_bytes(raw.try_into().expect("length checked"));
                let document = database
                    .entity_get(tx, &poll_document_key(tx, conv_id, timer_id, id)?)?
                    .ok_or_else(|| invalid_data("timer poll index target is missing"))?;
                documents.push(
                    serde_json::from_slice::<Value>(&document)
                        .map_err(|_| invalid_data("timer poll document is malformed"))?,
                );
            }
            encode_response(&documents, "timer poll log exceeds 8 MiB")
        }
    }
}

fn start_paid_check(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer_id: &str,
    request: &tofu_contracts::timer_management::PaidTimerCheck,
    at_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    use tofu_contracts::timer_management::{evaluation_refusal, model_check_instruction};
    let encode = |body: Value| Ok(Some(serde_json::to_vec(&body)?));
    let Some(timer) = read_document(database, tx, timer_id)?.map(Value::Object) else {
        return encode(json!({"outcome":"missing"}));
    };
    if let Some(outcome) = evaluation_refusal(&timer, request.poll_count) {
        return encode(json!({"outcome":outcome,"poll_count":timer["poll_count"]}));
    }
    if crate::worker_job::timer_evaluation_admitted(database, tx, timer_id, request.poll_count)? {
        return encode(json!({"outcome":"already_admitted"}));
    }
    let owner = tx.owner_user_id();
    let payer = &request.payer;
    if model_check_instruction(&timer) != Some(request.instruction.as_str())
        || !crate::tenant_user::account_is_active_owner(database, tx, &payer.wallet, owner)?
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Timer lost its exact active owner and instruction",
        ));
    }
    let price = payer
        .price
        .as_ref()
        .ok_or_else(|| invalid_input("Timer check lacks its route witness"))?;
    let terms = verified_timer_price(database, tx, price)?;
    let wallet: Value =
        serde_json::from_slice(&crate::billing::wallet_get(database, tx, &payer.wallet)?)?;
    if wallet["balance_micro"].as_i64().unwrap_or_default() < terms.held_micro {
        return encode(json!({"outcome":"insufficient_funds"}));
    }
    let admission = crate::worker_job::start_timer_check(
        database,
        tx,
        timer_id,
        request.poll_count,
        &request.worker_id,
        Some(payer.clone()),
        at_ms,
    )?;
    if !reserve_priced_evaluation(database, tx, timer_id, &admission, payer, &terms, at_ms)? {
        return Err(conflict("Timer wallet changed before Worker admission"));
    }
    encode(json!({"outcome":"admitted","evaluation":admission}))
}

fn verified_timer_price(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    price: &tofu_contracts::direct_model_pricing::DirectModelPriceWitness,
) -> io::Result<tofu_contracts::direct_model_pricing::DirectModelPriceTerms> {
    let refused = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Timer model price changed or is unavailable",
        )
    };
    let tenant = tx.tenant_id().to_string();
    if !price.tenant_label.is_empty() && price.tenant_label != tenant {
        return Err(refused());
    }
    let catalog =
        crate::model_routing::get(database, tx, &price.tenant_label)?.ok_or_else(refused)?;
    let catalog = serde_json::from_slice(&catalog)?;
    price
        .verified_terms(&catalog, tx.owner_user_id())
        .ok_or_else(refused)
}

fn admit_priced_evaluation(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
    payer: &tofu_contracts::timer_management::ModelCheckPayer,
    price: &tofu_contracts::direct_model_pricing::DirectModelPriceWitness,
    at_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    let response =
        |body: Value| -> io::Result<Option<Vec<u8>>> { Ok(Some(serde_json::to_vec(&body)?)) };
    if crate::worker_job::timer_evaluation_cursor(database, tx, timer, admission)? != 0 {
        return response(json!({"outcome":"already_admitted"}));
    }
    let terms = verified_timer_price(database, tx, price)?;
    if !reserve_priced_evaluation(database, tx, timer, admission, payer, &terms, at_ms)? {
        return response(json!({"outcome":"insufficient_funds"}));
    }
    response(json!({"outcome":"admitted","held_micro":terms.held_micro}))
}

fn reserve_priced_evaluation(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
    payer: &tofu_contracts::timer_management::ModelCheckPayer,
    terms: &tofu_contracts::direct_model_pricing::DirectModelPriceTerms,
    at_ms: u64,
) -> io::Result<bool> {
    if !crate::billing::apply_model_check_hold(
        database,
        tx,
        payer,
        &admission.worker_claim,
        terms,
        at_ms / 1000,
    )? {
        return Ok(false);
    }
    if !crate::worker_job::admit_timer_evaluation(database, tx, timer, admission)? {
        return Err(invalid_data("Timer wallet hold lost its evaluation fence"));
    }
    Ok(true)
}

fn scan_rows_paged(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    mut start: EntityKey,
    end: &EntityKey,
    limit: usize,
) -> io::Result<Vec<(EntityKey, Vec<u8>)>> {
    let mut rows = Vec::new();
    while limit == 0 || rows.len() < limit {
        let page_limit = if limit == 0 {
            MAX_ENTITY_RANGE_ROWS
        } else {
            (limit - rows.len()).min(MAX_ENTITY_RANGE_ROWS)
        };
        let page = database.entity_scan(tx, &start, end, page_limit)?;
        let page_is_full = page.len() == page_limit;
        let next_start = page
            .last()
            .map(|(key, _)| key.clone().exact_range())
            .transpose()?;
        rows.extend(page);
        if !page_is_full || (limit != 0 && rows.len() == limit) {
            break;
        }
        start = next_start
            .ok_or_else(|| invalid_data("timer index pagination lost its continuation"))?
            .1;
    }
    Ok(rows)
}

fn encode_documents<I>(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    rows: I,
    required_status: Option<&str>,
    allow_cross_owner: bool,
    recovery: bool,
) -> io::Result<Option<Vec<u8>>>
where
    I: Iterator<Item = (EntityKey, Vec<u8>)>,
{
    let mut documents = Vec::new();
    for (_, raw) in rows {
        let identity: Value =
            serde_json::from_slice(&raw).map_err(|_| invalid_data("timer index is malformed"))?;
        let owner = identity
            .get("owner_user_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("timer index owner is malformed"))?;
        if !allow_cross_owner && owner != tx.owner_user_id() {
            return Err(invalid_data("owner-local timer index crosses owner scope"));
        }
        let timer_id = identity
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("timer index ID is malformed"))?;
        let document = read_document_for_owner(database, tx, timer_id, owner)?
            .ok_or_else(|| invalid_data("timer index target is missing"))?;
        if required_status.is_some_and(|status| document["status"] != status) {
            return Err(invalid_data("timer status index target differs"));
        }
        let document = Value::Object(document);
        if recovery {
            documents.push(tofu_contracts::timer_management::recovery_projection(
                &document,
            ));
        } else {
            documents.push(document);
        }
    }
    encode_response(&documents, "timer list exceeds 8 MiB")
}

fn encode_response(documents: &[Value], exceeded: &'static str) -> io::Result<Option<Vec<u8>>> {
    let response = serde_json::to_vec(documents)
        .map_err(|_| invalid_data("timer response cannot be encoded"))?;
    if response.len() > MAX_LEGACY_DOCUMENT_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(exceeded));
    }
    Ok(Some(response))
}

pub(crate) fn delete_conversation(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<usize> {
    let prefix = conversation_prefix(conversation_id)?;
    let (start, end) = EntityKey::prefix_range(
        tx.tenant_id(),
        tx.owner_user_id(),
        TIMER_CONVERSATION_INDEX_NAMESPACE,
        &prefix,
    )?;
    let rows = scan_rows_paged(database, tx, start, &end, 0)?;
    let mut deleted = 0_usize;
    let mut deleted_active = 0_usize;
    for (_, raw) in rows {
        let identity: Value = serde_json::from_slice(&raw)
            .map_err(|_| invalid_data("conversation timer index is malformed"))?;
        if identity.get("owner_user_id").and_then(Value::as_u64) != Some(tx.owner_user_id()) {
            return Err(invalid_data("conversation timer index crosses owner scope"));
        }
        let timer_id = identity
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("conversation timer ID is malformed"))?;
        let document = read_document(database, tx, timer_id)?
            .ok_or_else(|| invalid_data("conversation timer index target is missing"))?;
        if text_field(&document, "conv_id")? != conversation_id {
            return Err(invalid_data("conversation timer index target differs"));
        }
        deleted_active += usize::from(text_field(&document, "status")? == "active");
        delete_indexes(database, tx, &document)?;
        versioned_document::delete(
            database,
            tx,
            document_key(tx, timer_id)?,
            LOGICAL_NAMESPACE,
            timer_id,
            None,
        )?;
        let claim = id_claim_key(tx, timer_id)?;
        let expected_claim = identity_value(&document)?;
        if database.entity_get(tx, &claim)?.as_deref() != Some(expected_claim.as_slice()) {
            return Err(invalid_data(
                "timer ID claim differs during conversation delete",
            ));
        }
        database.entity_delete(tx, claim)?;
        deleted += 1;
    }
    if deleted == 0 {
        return Ok(0);
    }
    let total = read_count(database, tx, TIMER_TOTAL_COUNT_NAMESPACE)?;
    let active = read_count(database, tx, TIMER_ACTIVE_COUNT_NAMESPACE)?;
    write_count(
        database,
        tx,
        TIMER_TOTAL_COUNT_NAMESPACE,
        total
            .checked_sub(deleted)
            .ok_or_else(|| invalid_data("timer total count underflows"))?,
    )?;
    write_count(
        database,
        tx,
        TIMER_ACTIVE_COUNT_NAMESPACE,
        active
            .checked_sub(deleted_active)
            .ok_or_else(|| invalid_data("timer active count underflows"))?,
    )?;
    for namespace in [
        TIMER_POLL_DOCUMENT_NAMESPACE,
        TIMER_POLL_TIME_INDEX_NAMESPACE,
        TIMER_POLL_ID_CLAIM_NAMESPACE,
    ] {
        let (start, end) =
            EntityKey::prefix_range(tx.tenant_id(), tx.owner_user_id(), namespace, &prefix)?;
        if !database.entity_scan(tx, &start, &end, 1)?.is_empty() {
            database.entity_retire_range(tx, &start, &end)?;
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_global_active_scan_crosses_the_entity_page_boundary_without_duplicates() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut write = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        for index in 0..=MAX_ENTITY_RANGE_ROWS {
            let key = global_key(
                &write,
                TIMER_GLOBAL_ACTIVE_CREATED_INDEX_NAMESPACE,
                format!("{index:08}").as_bytes(),
            )
            .unwrap();
            database
                .entity_put(&mut write, key, index.to_be_bytes().to_vec())
                .unwrap();
        }
        database.commit(write).unwrap();

        let mut read = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        let (start, end) =
            global_namespace_range(&read, TIMER_GLOBAL_ACTIVE_CREATED_INDEX_NAMESPACE).unwrap();
        let rows =
            scan_rows_paged(&database, &mut read, start, &end, MAX_ENTITY_RANGE_ROWS + 1).unwrap();
        assert_eq!(rows.len(), MAX_ENTITY_RANGE_ROWS + 1);
        for (index, (_, value)) in rows.into_iter().enumerate() {
            assert_eq!(value, index.to_be_bytes());
        }
    }
}
