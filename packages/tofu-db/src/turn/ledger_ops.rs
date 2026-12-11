//! Owner-scoped storage operations of the unified context ledger.
//!
//! Eight operations share one physical layout:
//!
//! * `turn.ledger.append_group` (command) — append one atomic `TurnGroup`,
//!   derive every L1/lineage field, maintain the in-transaction search terms,
//!   compute passive recall, reconcile watermarks and persist any synchronous
//!   deterministic archive the emergency ladder demanded.
//! * `turn.ledger.compile_view` (query) — the pure four-layer view compiler.
//! * `turn.compaction.load_slice` (query) — complete-TurnGroup slices for the
//!   resident background summarizer (`512 KiB` response bound).
//! * `turn.compaction.seal_episode` / `turn.compaction.seal_era` (commands) —
//!   CAS-fenced archive commits with deterministic degradation.
//! * `turn.rule_board.mutate` (command) — the main model's only long-term rule
//!   writer; it never touches `FrameMeta::anchored_rules_snapshot`.
//! * `turn.ledger.recall_span` (query) — lossless paging over raw spans.
//! * `turn.frame.fold` (command) — enter/fold sub-frames and the crash-restart
//!   `settle_cold_resume` alignment.
//!
//! `reset_frame` is an internal helper, not a storage operation: the host
//! `turn.attempt.create` transaction calls it when a `regenerate` /
//! `checkpoint_resume` rewrite invalidates a frame's append-only epoch, so the
//! rewritten canonical Turn and the frame retirement commit atomically.
//!
//! Full span bodies are versioned documents (blob backed above the 8 KiB
//! inline bound). A compact inline `SpanMeta` row per span lets write-time
//! reconciliation and view compilation group tokens without materializing a
//! single tool body. The ledger's own inverted index is written in the same
//! transaction as the span or episode it names, so passive recall never scans
//! and never sees a half-committed record.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{
    MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES, MAX_ENTITY_INLINE_VALUE_BYTES, RECORD_DOCUMENT_NAMESPACE,
};
use crate::versioned_document::{self, PutRequest};

use super::context_compiler::{compile_view_readonly, select_query_bounds, CompileMode};
use super::fallback_seal::{synthesize_deterministic_episode, synthesize_deterministic_era};
use super::l1_skeleton::{
    build_l1_content_stub, build_passive_recall_attachment, calibrated_token_count,
    compact_tool_arguments_json, compute_dual_span_token_costs, derive_lineage_key,
    utf8_prefix_by_bytes,
};
use super::reconcile_watermarks::{
    compute_history_budget, evict_excess_eras, reconcile_watermarks_on_commit,
    resolve_span_render_mode, settle_cold_resume_meta, ArchiveTokenBreakdown, EraRollupTicket,
    LoopProjectionPolicy, ReconcileOutcome, SpanHeader, SpanRenderMode, SpanRoleKind,
    TurnGroupSummary, ERA_ROLLUP_BATCH_SIZE, POLICY_AUTOPILOT_WORKFLOW, POLICY_CODING_REACT,
    POLICY_ORDINARY_CHAT, POLICY_SUBAGENT_SWARM,
};
use super::span_ledger::{
    build_episode_span_slice, render_recall_span_page, ArchiveOrigin, EpisodeBlock, EraBlock,
    FrameId, FrameMeta, LineageKey, ReasoningBlock, RuleBoard, SeqNo, SpanRecord, SpanRole,
    ToolCallSpec, TurnGroupId,
};

/// Full span bodies and small frame documents are versioned documents.
pub(crate) const SPAN_NAMESPACE: &str = "turn.ledger.span.v1";
pub(crate) const SPAN_META_NAMESPACE: &str = "turn.ledger.span_meta.v1";
pub(crate) const EPISODE_NAMESPACE: &str = "turn.ledger.episode.v1";
pub(crate) const ERA_NAMESPACE: &str = "turn.ledger.era.v1";
pub(crate) const META_NAMESPACE: &str = "turn.ledger.frame_meta.v1";
pub(crate) const HEAD_NAMESPACE: &str = "turn.ledger.frame_head.v1";
pub(crate) const RULE_BOARD_NAMESPACE: &str = "turn.ledger.rule_board.v1";
pub(crate) const SPAN_TERM_NAMESPACE: &str = "turn.ledger.span_term.v1";
/// Retained in `CONVERSATION_SCOPED_NAMESPACES` so legacy rows are purged on
/// conversation deletion; no new rows are written.
pub(crate) const EPISODE_TERM_NAMESPACE: &str = "turn.ledger.episode_term.v1";
/// O(1) point index of folded child frames in a parent frame.
pub(crate) const SUBFRAME_RECEIPT_NAMESPACE: &str = "turn.ledger.subframe_receipt.v1";

/// Every ledger key starts with the conversation, then the frame, so a
/// conversation delete retires all of it through one prefix range.
pub(crate) const CONVERSATION_SCOPED_NAMESPACES: &[&str] = &[
    SPAN_NAMESPACE,
    SPAN_META_NAMESPACE,
    EPISODE_NAMESPACE,
    ERA_NAMESPACE,
    META_NAMESPACE,
    HEAD_NAMESPACE,
    RULE_BOARD_NAMESPACE,
    SPAN_TERM_NAMESPACE,
    EPISODE_TERM_NAMESPACE,
    SUBFRAME_RECEIPT_NAMESPACE,
];

const MAX_SPANS_PER_GROUP: usize = 512;
const MAX_SPAN_BYTES: usize = 32 * 1024 * 1024;
const MAX_SYSTEM_PROMPT_BYTES: usize = 1024 * 1024;
const MAX_RECALL_SPANS: u64 = 20;
const LOAD_SLICE_MAX_BYTES: usize = 512 * 1024;
const SPAN_META_MAX_BYTES: usize = MAX_ENTITY_INLINE_VALUE_BYTES;
/// Keep inline L1 preview payloads comfortably under `MAX_ENTITY_INLINE_VALUE_BYTES`
/// so `SPAN_META_NAMESPACE` rows never spill to blob storage.
const MAX_INLINE_L1_PREVIEW_BYTES: usize = MAX_ENTITY_INLINE_VALUE_BYTES / 2;
const MAX_TERM_BYTES: usize = 64;
const MAX_TERMS_PER_TEXT: usize = 24;
const MAX_PASSIVE_CANDIDATES: usize = 200;
const MAX_PASSIVE_RECALLED: usize = 8;
const TERM_ROW_VALUE: &[u8] = b"1";

/// Literal conflict raised by a stale archive CAS. The semantic layer maps it
/// to the `StaleCasRejected` conflict fence so the background worker can drop
/// its expired result instead of retrying forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StaleCasRejected;

impl fmt::Display for StaleCasRejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("StaleCasRejected")
    }
}

impl std::error::Error for StaleCasRejected {}

fn stale_cas() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, StaleCasRejected)
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn resource_bound(message: &'static str) -> io::Error {
    invalid_input(message)
}

// ---------------------------------------------------------------------------
// Physical key layout
// ---------------------------------------------------------------------------

fn conversation_tag(conversation_id: &str) -> io::Result<String> {
    if conversation_id.is_empty() || conversation_id.chars().count() > 256 {
        return Err(invalid_input("invalid ledger conversation identity"));
    }
    Ok(format!("{:04x}{conversation_id}", conversation_id.len()))
}

/// Exact ledger key prefix of one conversation, exposed so conversation
/// deletion retires every ledger namespace with one range each.
pub(crate) fn conversation_prefix(conversation_id: &str) -> io::Result<String> {
    conversation_tag(conversation_id)
}

fn frame_prefix(conversation_id: &str, frame_id: FrameId) -> io::Result<String> {
    Ok(format!(
        "{}{:016x}",
        conversation_tag(conversation_id)?,
        frame_id.0
    ))
}

fn frame_key(conversation_id: &str, frame_id: FrameId) -> io::Result<String> {
    frame_prefix(conversation_id, frame_id)
}

fn span_key(conversation_id: &str, frame_id: FrameId, seq_no: SeqNo) -> io::Result<String> {
    Ok(format!(
        "{}{:016x}",
        frame_prefix(conversation_id, frame_id)?,
        seq_no
    ))
}

fn record_entity(
    transaction: &AuthorityTransaction,
    namespace: &str,
    logical_key: &str,
) -> io::Result<EntityKey> {
    let composite = versioned_document::record_composite_key(namespace, logical_key)?;
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        RECORD_DOCUMENT_NAMESPACE,
        &composite,
    )
}

pub(crate) fn record_prefix_range(
    transaction: &AuthorityTransaction,
    namespace: &str,
    logical_prefix: &str,
) -> io::Result<(EntityKey, EntityKey)> {
    let composite = versioned_document::record_composite_key(namespace, logical_prefix)?;
    EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        RECORD_DOCUMENT_NAMESPACE,
        &composite,
    )
}

fn read_doc(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    logical_key: &str,
) -> io::Result<Option<(Value, u64)>> {
    let key = record_entity(transaction, namespace, logical_key)?;
    let Some((bytes, version)) = versioned_document::get_value_with_version(
        database,
        transaction,
        &key,
        namespace,
        logical_key,
    )?
    else {
        return Ok(None);
    };
    let value = serde_json::from_slice(&bytes)
        .map_err(|_| invalid_data("ledger document is not valid JSON"))?;
    Ok(Some((value, version)))
}

fn write_doc(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    logical_key: &str,
    value: &Value,
    updated_at_ms: u64,
) -> io::Result<()> {
    let key = record_entity(transaction, namespace, logical_key)?;
    let bytes =
        serde_json::to_vec(value).map_err(|_| invalid_data("ledger document cannot be encoded"))?;
    versioned_document::put(
        database,
        transaction,
        PutRequest {
            key,
            namespace: namespace.to_owned(),
            logical_key: logical_key.to_owned(),
            value_json: bytes,
            expected_version: None,
            updated_at_ms: updated_at_ms.max(1),
        },
    )?;
    Ok(())
}

/// Decoded (logical key, value) rows of one scan.
fn scan_docs(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    start: &EntityKey,
    end: &EntityKey,
    maximum_bytes: usize,
) -> io::Result<Vec<(String, Value)>> {
    let mut rows = Vec::new();
    let mut start = start.clone();
    loop {
        let page = database.entity_scan(
            transaction,
            &start,
            end,
            crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS,
        )?;
        let Some((last, _)) = page.last() else {
            return Ok(rows);
        };
        let count = page.len();
        for (_, stored) in &page {
            let (logical, value, bytes) =
                versioned_document::materialize_stored_document_value_and_bytes_bounded(
                    database,
                    transaction.tenant_id(),
                    transaction.owner_user_id(),
                    stored,
                    namespace,
                    maximum_bytes,
                )?;
            rows.push((logical.clone(), value));
            if bytes.len() > maximum_bytes {
                return Err(resource_bound("ledger scan row exceeds its byte bound"));
            }
        }
        if count < crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS {
            return Ok(rows);
        }
        let mut next = last.encoded().to_vec();
        next.push(0);
        start = EntityKey::from_encoded(next)?;
    }
}

fn scan_doc_range(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    logical_start: &str,
    logical_end: &str,
    maximum_bytes: usize,
) -> io::Result<Vec<(String, Value)>> {
    let start = record_entity(transaction, namespace, logical_start)?;
    let end = record_entity(transaction, namespace, logical_end)?;
    scan_docs(
        database,
        transaction,
        namespace,
        &start,
        &end,
        maximum_bytes,
    )
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ToolCallL1Meta {
    id: String,
    name: String,
    arguments_l1_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SpanL1Preview {
    l1_stub_text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCallL1Meta>,
}

/// Inline metadata row of one span. It is the only row every append reads
/// back and also carries the compact L1 preview when it fits within the
/// inline bound, so `compile_view`, `load_slice`, and `mirror_episode_archive`
/// avoid loading full `SPAN_NAMESPACE` blobs for L1/Tombstone/MicroReceipt spans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SpanMeta {
    seq_no: SeqNo,
    turn_group_id: TurnGroupId,
    role: SpanRole,
    lineage_key: LineageKey,
    raw_token_cost: u32,
    l1_token_cost: u32,
    content_bytes: u32,
    #[serde(default)]
    created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l1_preview: Option<SpanL1Preview>,
}

impl SpanMeta {
    fn from_span(span: &SpanRecord) -> Self {
        let preview_bytes = span.l1_stub_text.len()
            + span
                .tool_calls
                .iter()
                .map(|call| call.id.len() + call.name.len() + call.arguments_l1_json.len())
                .sum::<usize>();
        let l1_preview = (preview_bytes <= MAX_INLINE_L1_PREVIEW_BYTES).then(|| SpanL1Preview {
            l1_stub_text: span.l1_stub_text.clone(),
            tool_calls: span
                .tool_calls
                .iter()
                .map(|call| ToolCallL1Meta {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments_l1_json: call.arguments_l1_json.clone(),
                })
                .collect(),
        });
        Self {
            seq_no: span.seq_no,
            turn_group_id: span.turn_group_id,
            role: span.role.clone(),
            lineage_key: span.lineage_key.clone(),
            raw_token_cost: span.raw_token_cost,
            l1_token_cost: span.l1_token_cost,
            content_bytes: u32::try_from(span.content_text.len()).unwrap_or(u32::MAX),
            created_at_ms: span.created_at_ms,
            l1_preview,
        }
    }

    fn header(&self) -> SpanHeader {
        let role = match self.role {
            SpanRole::User => SpanRoleKind::User,
            SpanRole::Assistant => SpanRoleKind::Assistant,
            SpanRole::ToolResult { .. } => SpanRoleKind::ToolResult,
            SpanRole::SubFrameReceipt { .. } => SpanRoleKind::SubFrameReceipt,
        };
        SpanHeader {
            seq_no: self.seq_no,
            role,
            lineage_key: self.lineage_key.clone(),
            raw_token_cost: self.raw_token_cost,
            l1_token_cost: self.l1_token_cost,
        }
    }

    /// Materializes a `SpanRecord` from inline metadata alone. Callers that
    /// render `L1Stub` require `self.l1_preview.is_some()`, while `Tombstone`
    /// and `MicroReceipt` need only `seq_no`, `role`, and `content_bytes`.
    fn to_inline_span_record(&self, owner: &LedgerOwner) -> SpanRecord {
        let (l1_stub_text, tool_calls) = match &self.l1_preview {
            Some(preview) => (
                preview.l1_stub_text.clone(),
                preview
                    .tool_calls
                    .iter()
                    .map(|call| ToolCallSpec {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments_json: String::new(),
                        arguments_l1_json: call.arguments_l1_json.clone(),
                    })
                    .collect(),
            ),
            None => (String::new(), Vec::new()),
        };
        SpanRecord {
            owner_user_id: owner.owner_user_id,
            seq_no: self.seq_no,
            frame_id: owner.frame_id,
            turn_group_id: self.turn_group_id,
            role: self.role.clone(),
            reasoning_blocks: Vec::new(),
            content_text: String::new(),
            content_bytes: Some(self.content_bytes),
            images: Vec::new(),
            videos: Vec::new(),
            l0_recalled_attachment: None,
            content_sha256: [0u8; 32],
            tool_calls,
            lineage_key: self.lineage_key.clone(),
            raw_token_cost: self.raw_token_cost,
            l1_stub_text,
            l1_token_cost: self.l1_token_cost,
            created_at_ms: self.created_at_ms,
        }
    }

    /// Materializes a recall-ready `SpanRecord` after the raw cold-horizon blob
    /// has been reclaimed, populating `content_text` and `arguments_json` from
    /// the preserved inline `l1_preview` so `render_recall_span_page` stays
    /// informative without hitting missing storage rows.
    fn to_recalled_l1_span_record(&self, owner: &LedgerOwner) -> SpanRecord {
        let mut record = self.to_inline_span_record(owner);
        record.content_text = if record.l1_stub_text.is_empty() {
            "[reclaimed cold-horizon raw span]".to_owned()
        } else {
            format!(
                "[reclaimed cold-horizon raw span; showing L1 preview]\n{}",
                record.l1_stub_text
            )
        };
        for call in &mut record.tool_calls {
            if call.arguments_json.is_empty() {
                call.arguments_json = call.arguments_l1_json.clone();
            }
        }
        record
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrameHead {
    next_seq: SeqNo,
    next_group: u64,
}

impl Default for FrameHead {
    fn default() -> Self {
        Self {
            next_seq: 1,
            next_group: 1,
        }
    }
}

// ---------------------------------------------------------------------------
// Public operation values
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum LedgerOp {
    AppendGroup(AppendGroupRequest),
    CompileView(CompileViewRequest),
    LoadSlice(LoadSliceRequest),
    SealEpisode(SealEpisodeRequest),
    SealEra(SealEraRequest),
    MutateRuleBoard(MutateRuleBoardRequest),
    RecallSpan(RecallSpanRequest),
    FoldFrame(FoldFrameRequest),
}

#[derive(Debug, Clone)]
pub(crate) struct LedgerOwner {
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub frame_id: FrameId,
}

#[derive(Debug, Clone)]
pub(crate) struct IncomingSpan {
    pub role: SpanRole,
    pub content_text: String,
    pub images: Vec<Value>,
    pub videos: Vec<Value>,
    pub reasoning_blocks: Vec<ReasoningBlock>,
    pub tool_calls: Vec<ToolCallSpec>,
    pub tool_arguments_json: Option<String>,
    pub l0_recalled_attachment: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AppendGroupRequest {
    pub owner: LedgerOwner,
    pub turn_group_id: Option<u64>,
    pub created_at_ms: u64,
    pub spans: Vec<IncomingSpan>,
    pub b_hist_tokens: u32,
    pub policy: LoopProjectionPolicy,
}

#[derive(Debug, Clone)]
pub(crate) struct CompileViewRequest {
    pub owner: LedgerOwner,
    pub mode: CompileMode,
    pub system_prompt: String,
}

#[derive(Debug, Clone)]
pub(crate) enum LoadSliceKind {
    EpisodeSpans {
        seq_start: SeqNo,
        seq_end: SeqNo,
    },
    EraEpisodes {
        episode_start: u64,
        episode_end: u64,
    },
    /// Read-only snapshot of all sealed episodes, eras, and active rule_board
    /// entries for online project-memory backfill (`docs/PROJECT_MEMORY.md`).
    ArchiveSnapshot {
        after_episode_id: u64,
        after_era_id: u64,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct LoadSliceRequest {
    pub owner: LedgerOwner,
    pub kind: LoadSliceKind,
}

#[derive(Debug, Clone)]
pub(crate) struct SealEpisodeRequest {
    pub owner: LedgerOwner,
    pub expected_prev_sealed_seq: SeqNo,
    pub covered_seq_range: (SeqNo, SeqNo),
    pub fallback_deterministic: bool,
    pub episode_payload: Option<Value>,
    pub created_at_ms: u64,
    pub b_hist_tokens: u32,
    pub policy: LoopProjectionPolicy,
}

#[derive(Debug, Clone)]
pub(crate) struct SealEraRequest {
    pub owner: LedgerOwner,
    pub expected_prev_era_covered_ep: u64,
    pub covered_episode_range: (u64, u64),
    pub fallback_deterministic: bool,
    pub era_payload: Option<Value>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct MutateRuleBoardRequest {
    pub owner: LedgerOwner,
    pub key: String,
    pub value: Option<String>,
    pub updated_by_seq: SeqNo,
}

#[derive(Debug, Clone)]
pub(crate) struct RecallSpanRequest {
    pub owner: LedgerOwner,
    pub caller_frame_id: Option<FrameId>,
    pub seq_start: SeqNo,
    pub seq_end: SeqNo,
    pub byte_offset: usize,
    pub keyword_filter: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum FoldOp {
    Enter {
        parent_frame_id: FrameId,
        child_frame_id: Option<FrameId>,
    },
    Fold {
        child_frame_id: FrameId,
        receipt_text: Option<String>,
    },
    SettleColdResume,
}

#[derive(Debug, Clone)]
pub(crate) struct FoldFrameRequest {
    pub owner: LedgerOwner,
    pub op: FoldOp,
    pub created_at_ms: u64,
    pub b_hist_tokens: u32,
    pub policy: LoopProjectionPolicy,
}

// ---------------------------------------------------------------------------
// Parsing (the semantic layer compiles a request into one of these values)
// ---------------------------------------------------------------------------

fn required_u64(payload: &Map<String, Value>, key: &'static str) -> io::Result<u64> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_input(key))
}

fn optional_u64(payload: &Map<String, Value>, key: &str) -> io::Result<Option<u64>> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| invalid_input(key)),
    }
}

fn required_string<'a>(
    payload: &'a Map<String, Value>,
    key: &'static str,
    max_chars: usize,
) -> io::Result<&'a str> {
    let value = payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_input(key))?;
    if value.is_empty() || value.chars().count() > max_chars {
        return Err(invalid_input(key));
    }
    Ok(value)
}

fn optional_string(payload: &Map<String, Value>, key: &str) -> io::Result<Option<String>> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid_input(key)),
    }
}

fn policy_from_payload(payload: &Map<String, Value>) -> io::Result<LoopProjectionPolicy> {
    let policy = match payload.get("policy").and_then(Value::as_str) {
        None => POLICY_CODING_REACT,
        Some("ordinary_chat") => POLICY_ORDINARY_CHAT,
        Some("coding_react") => POLICY_CODING_REACT,
        Some("autopilot_workflow") => POLICY_AUTOPILOT_WORKFLOW,
        Some("subagent_swarm") => POLICY_SUBAGENT_SWARM,
        Some(_) => return Err(invalid_input("policy")),
    };
    policy.validate().map_err(|_| invalid_input("policy"))?;
    Ok(policy)
}

fn history_budget_from_payload(payload: &Map<String, Value>) -> io::Result<u32> {
    if let Some(value) = payload.get("b_hist_tokens").and_then(Value::as_u64) {
        let value = u32::try_from(value).map_err(|_| invalid_input("b_hist_tokens"))?;
        if value < 1 {
            return Err(invalid_input("b_hist_tokens"));
        }
        return Ok(value);
    }
    let Some(limit) = payload.get("model_context_limit").and_then(Value::as_u64) else {
        return Err(invalid_input("b_hist_tokens or model_context_limit"));
    };
    let limit = u32::try_from(limit).map_err(|_| invalid_input("model_context_limit"))?;
    let overhead = optional_u64(payload, "fixed_overhead_tokens")?
        .unwrap_or(0)
        .try_into()
        .map_err(|_| invalid_input("fixed_overhead_tokens"))?;
    let max_output = optional_u64(payload, "max_output_tokens")?
        .unwrap_or(0)
        .try_into()
        .map_err(|_| invalid_input("max_output_tokens"))?;
    Ok(compute_history_budget(limit, overhead, max_output, 1200))
}

fn reasoning_blocks_from_value(value: Option<&Value>) -> io::Result<Vec<ReasoningBlock>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid_input("reasoning_blocks"));
    };
    if items.len() > 64 {
        return Err(invalid_input("reasoning_blocks"));
    }
    let mut blocks = Vec::with_capacity(items.len());
    for item in items {
        let Some(object) = item.as_object() else {
            return Err(invalid_input("reasoning_blocks"));
        };
        let text = object
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let signature = object
            .get("signature")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let redacted_data = object
            .get("redacted_data")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let provider_hint = object
            .get("provider_hint")
            .and_then(Value::as_str)
            .map(str::to_owned);
        blocks.push(ReasoningBlock {
            text,
            signature,
            redacted_data,
            provider_hint,
        });
    }
    Ok(blocks)
}

fn tool_calls_from_value(value: Option<&Value>) -> io::Result<Vec<ToolCallSpec>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid_input("tool_calls"));
    };
    if items.len() > 128 {
        return Err(invalid_input("tool_calls"));
    }
    let mut calls = Vec::with_capacity(items.len());
    for item in items {
        let Some(object) = item.as_object() else {
            return Err(invalid_input("tool_calls"));
        };
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_input("tool_calls.id"))?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_input("tool_calls.name"))?;
        if id.is_empty() || id.chars().count() > 256 || name.is_empty() || name.len() > 128 {
            return Err(invalid_input("tool_calls"));
        }
        let arguments_json = match object.get("arguments_json") {
            None | Some(Value::Null) => "{}".to_owned(),
            Some(Value::String(value)) => value.clone(),
            Some(_) => return Err(invalid_input("tool_calls.arguments_json")),
        };
        calls.push(ToolCallSpec {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments_json,
            arguments_l1_json: String::new(),
        });
    }
    Ok(calls)
}

fn owner_from_payload(
    payload: &Map<String, Value>,
    authenticated_owner: u64,
) -> io::Result<LedgerOwner> {
    let owner_user_id = match (payload.get("user_id"), payload.get("owner_user_id")) {
        (Some(value), _) | (_, Some(value)) => value
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or_else(|| invalid_input("owner"))?,
        (None, None) => return Err(invalid_input("owner")),
    };
    if owner_user_id != authenticated_owner {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "ledger owner mismatch",
        ));
    }
    let conversation_id = required_string(payload, "conversation_id", 256)?.to_owned();
    let frame_id = FrameId(optional_u64(payload, "frame_id")?.unwrap_or(0));
    Ok(LedgerOwner {
        owner_user_id,
        conversation_id,
        frame_id,
    })
}

pub(crate) fn parse(
    operation: &str,
    payload: &Map<String, Value>,
    authenticated_owner: u64,
) -> io::Result<Option<LedgerOp>> {
    let parsed = match operation {
        "turn.ledger.append_group" => {
            let owner = owner_from_payload(payload, authenticated_owner)?;
            let turn_group_id = optional_u64(payload, "turn_group_id")?;
            let created_at_ms = optional_u64(payload, "created_at_ms")?.unwrap_or(0);
            let spans_value = payload
                .get("spans")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid_input("spans"))?;
            if spans_value.is_empty() || spans_value.len() > MAX_SPANS_PER_GROUP {
                return Err(invalid_input("spans"));
            }
            let mut spans = Vec::with_capacity(spans_value.len());
            for span in spans_value {
                let Some(object) = span.as_object() else {
                    return Err(invalid_input("spans"));
                };
                let role_tag = object
                    .get("role")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_input("spans.role"))?;
                let content_text = object
                    .get("content_text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if content_text.len() > MAX_SPAN_BYTES {
                    return Err(resource_bound("span content exceeds its byte bound"));
                }
                let role = match role_tag {
                    "user" => SpanRole::User,
                    "assistant" => SpanRole::Assistant,
                    "tool_result" => SpanRole::ToolResult {
                        tool_call_id: object
                            .get("tool_call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        tool_name: object
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        is_error: object
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    },
                    "subframe_receipt" => SpanRole::SubFrameReceipt {
                        child_frame: FrameId(
                            object
                                .get("child_frame_id")
                                .and_then(Value::as_u64)
                                .ok_or_else(|| invalid_input("spans.child_frame_id"))?,
                        ),
                    },
                    _ => return Err(invalid_input("spans.role")),
                };
                let images = match object.get("images") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) => items.clone(),
                    Some(_) => return Err(invalid_input("spans.images")),
                };
                let videos = match object.get("videos") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) => items.clone(),
                    Some(_) => return Err(invalid_input("spans.videos")),
                };
                spans.push(IncomingSpan {
                    role,
                    content_text,
                    images,
                    videos,
                    reasoning_blocks: reasoning_blocks_from_value(object.get("reasoning_blocks"))?,
                    tool_calls: tool_calls_from_value(object.get("tool_calls"))?,
                    tool_arguments_json: optional_string(object, "tool_arguments_json")?,
                    l0_recalled_attachment: optional_string(object, "l0_recalled_attachment")?,
                });
            }
            Some(LedgerOp::AppendGroup(AppendGroupRequest {
                owner,
                turn_group_id,
                created_at_ms,
                spans,
                b_hist_tokens: history_budget_from_payload(payload)?,
                policy: policy_from_payload(payload)?,
            }))
        }
        "turn.ledger.compile_view" => {
            let owner = owner_from_payload(payload, authenticated_owner)?;
            let mode = match payload.get("mode").and_then(Value::as_str) {
                None | Some("normal") => CompileMode::Normal,
                Some("cold_handoff") => CompileMode::ColdHandoff,
                Some(_) => return Err(invalid_input("mode")),
            };
            let system_prompt = match payload.get("system_prompt") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(value)) => {
                    if value.len() > MAX_SYSTEM_PROMPT_BYTES {
                        return Err(resource_bound("system prompt exceeds its byte bound"));
                    }
                    value.clone()
                }
                Some(_) => return Err(invalid_input("system_prompt")),
            };
            Some(LedgerOp::CompileView(CompileViewRequest {
                owner,
                mode,
                system_prompt,
            }))
        }
        "turn.compaction.load_slice" => {
            let owner = owner_from_payload(payload, authenticated_owner)?;
            let kind = match payload.get("kind").and_then(Value::as_str) {
                Some("episode_spans") => {
                    let seq_start = required_u64(payload, "seq_start")?;
                    let seq_end = required_u64(payload, "seq_end")?.max(seq_start);
                    LoadSliceKind::EpisodeSpans { seq_start, seq_end }
                }
                Some("era_episodes") => {
                    let episode_start = required_u64(payload, "episode_start")?;
                    let episode_end = required_u64(payload, "episode_end")?.max(episode_start);
                    LoadSliceKind::EraEpisodes {
                        episode_start,
                        episode_end,
                    }
                }
                Some("archive_snapshot") => {
                    let after_episode_id = optional_u64(payload, "after_episode_id")?.unwrap_or(0);
                    let after_era_id = optional_u64(payload, "after_era_id")?.unwrap_or(0);
                    LoadSliceKind::ArchiveSnapshot {
                        after_episode_id,
                        after_era_id,
                    }
                }
                _ => return Err(invalid_input("kind")),
            };
            Some(LedgerOp::LoadSlice(LoadSliceRequest { owner, kind }))
        }
        "turn.compaction.seal_episode" => {
            let owner = owner_from_payload(payload, authenticated_owner)?;
            let fallback = payload
                .get("fallback_deterministic")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (seq_start, seq_end) = if let Some(range) = payload.get("covered_seq_range") {
                let array = range
                    .as_array()
                    .filter(|array| array.len() == 2)
                    .ok_or_else(|| invalid_input("covered_seq_range"))?;
                (
                    array[0]
                        .as_u64()
                        .ok_or_else(|| invalid_input("covered_seq_range"))?,
                    array[1]
                        .as_u64()
                        .ok_or_else(|| invalid_input("covered_seq_range"))?,
                )
            } else {
                (
                    required_u64(payload, "covered_seq_start")?,
                    required_u64(payload, "covered_seq_end")?,
                )
            };
            if seq_start < 1 || seq_end < seq_start {
                return Err(invalid_input("covered_seq_range"));
            }
            let episode_payload = payload.get("episode_payload").cloned();
            if !fallback && episode_payload.is_none() {
                return Err(invalid_input("episode_payload or fallback_deterministic"));
            }
            Some(LedgerOp::SealEpisode(SealEpisodeRequest {
                owner,
                expected_prev_sealed_seq: required_u64(payload, "expected_prev_sealed_seq")?,
                covered_seq_range: (seq_start, seq_end),
                fallback_deterministic: fallback,
                episode_payload,
                created_at_ms: optional_u64(payload, "created_at_ms")?.unwrap_or(0),
                b_hist_tokens: history_budget_from_payload(payload)?,
                policy: policy_from_payload(payload)?,
            }))
        }
        "turn.compaction.seal_era" => {
            let owner = owner_from_payload(payload, authenticated_owner)?;
            let fallback = payload
                .get("fallback_deterministic")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (episode_start, episode_end) =
                if let Some(range) = payload.get("covered_episode_range") {
                    let array = range
                        .as_array()
                        .filter(|array| array.len() == 2)
                        .ok_or_else(|| invalid_input("covered_episode_range"))?;
                    (
                        array[0]
                            .as_u64()
                            .ok_or_else(|| invalid_input("covered_episode_range"))?,
                        array[1]
                            .as_u64()
                            .ok_or_else(|| invalid_input("covered_episode_range"))?,
                    )
                } else {
                    (
                        required_u64(payload, "covered_episode_start")?,
                        required_u64(payload, "covered_episode_end")?,
                    )
                };
            if episode_start < 1 || episode_end < episode_start {
                return Err(invalid_input("covered_episode_range"));
            }
            let era_payload = payload.get("era_payload").cloned();
            if !fallback && era_payload.is_none() {
                return Err(invalid_input("era_payload or fallback_deterministic"));
            }
            let _ = history_budget_from_payload(payload)?;
            let _ = policy_from_payload(payload)?;
            Some(LedgerOp::SealEra(SealEraRequest {
                owner,
                expected_prev_era_covered_ep: required_u64(
                    payload,
                    "expected_prev_era_covered_ep",
                )?,
                covered_episode_range: (episode_start, episode_end),
                fallback_deterministic: fallback,
                era_payload,
                created_at_ms: optional_u64(payload, "created_at_ms")?.unwrap_or(0),
            }))
        }
        "turn.rule_board.mutate" => {
            let owner = owner_from_payload(payload, authenticated_owner)?;
            let op = required_string(payload, "op", 16)?.to_owned();
            if op != "set" && op != "remove" {
                return Err(invalid_input("op"));
            }
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .ok_or_else(|| invalid_input("key"))?;
            let key_ok = !key.is_empty()
                && key.len() <= 64
                && key.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'_' | b'.' | b'-')
                });
            if !key_ok {
                return Err(invalid_input("key"));
            }
            let value = if op == "set" {
                let value = payload
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| invalid_input("value"))?;
                Some(utf8_prefix_by_bytes(value, 256).to_owned())
            } else {
                None
            };
            Some(LedgerOp::MutateRuleBoard(MutateRuleBoardRequest {
                owner,
                key: key.to_owned(),
                value,
                updated_by_seq: optional_u64(payload, "updated_by_seq")?.unwrap_or(0),
            }))
        }
        "turn.ledger.recall_span" => {
            let owner = owner_from_payload(payload, authenticated_owner)?;
            let seq_start = required_u64(payload, "seq_start")?.max(1);
            let seq_end = optional_u64(payload, "seq_end")?
                .unwrap_or(seq_start)
                .max(seq_start)
                .min(seq_start.saturating_add(MAX_RECALL_SPANS - 1));
            Some(LedgerOp::RecallSpan(RecallSpanRequest {
                owner,
                caller_frame_id: optional_u64(payload, "caller_frame_id")?.map(FrameId),
                seq_start,
                seq_end,
                byte_offset: optional_u64(payload, "byte_offset")?
                    .unwrap_or(0)
                    .try_into()
                    .map_err(|_| invalid_input("byte_offset"))?,
                keyword_filter: optional_string(payload, "keyword_filter")?,
            }))
        }
        "turn.frame.fold" => {
            let owner = owner_from_payload(payload, authenticated_owner)?;
            let op = match payload.get("op").and_then(Value::as_str) {
                Some("enter") => FoldOp::Enter {
                    parent_frame_id: FrameId(
                        optional_u64(payload, "parent_frame_id")?.unwrap_or(owner.frame_id.0),
                    ),
                    child_frame_id: optional_u64(payload, "child_frame_id")?.map(FrameId),
                },
                Some("fold") => FoldOp::Fold {
                    child_frame_id: FrameId(
                        optional_u64(payload, "child_frame_id")?
                            .ok_or_else(|| invalid_input("child_frame_id"))?,
                    ),
                    receipt_text: optional_string(payload, "receipt_text")?,
                },
                Some("settle_cold_resume") => FoldOp::SettleColdResume,
                _ => return Err(invalid_input("op")),
            };
            Some(LedgerOp::FoldFrame(FoldFrameRequest {
                owner,
                op,
                created_at_ms: optional_u64(payload, "created_at_ms")?.unwrap_or(0),
                b_hist_tokens: history_budget_from_payload(payload)?,
                policy: policy_from_payload(payload)?,
            }))
        }
        _ => None,
    };
    Ok(parsed)
}

fn now_ms(created_at_ms: u64) -> u64 {
    if created_at_ms > 0 {
        created_at_ms
    } else {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(1)
            .max(1)
    }
}

// ---------------------------------------------------------------------------
// Frame documents
// ---------------------------------------------------------------------------

fn load_meta(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
) -> io::Result<FrameMeta> {
    let key = frame_key(&owner.conversation_id, owner.frame_id)?;
    match read_doc(database, transaction, META_NAMESPACE, &key)? {
        Some((value, _)) => serde_json::from_value(value)
            .map_err(|_| invalid_data("ledger frame meta is malformed")),
        None => Ok(FrameMeta::new(owner.frame_id, None)),
    }
}

fn store_meta(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    meta: &FrameMeta,
    at_ms: u64,
) -> io::Result<()> {
    let key = frame_key(&owner.conversation_id, owner.frame_id)?;
    let value =
        serde_json::to_value(meta).map_err(|_| invalid_data("frame meta cannot be encoded"))?;
    write_doc(database, transaction, META_NAMESPACE, &key, &value, at_ms)
}

fn load_rules(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    frame_id: FrameId,
) -> io::Result<RuleBoard> {
    let key = frame_key(conversation_id, frame_id)?;
    match read_doc(database, transaction, RULE_BOARD_NAMESPACE, &key)? {
        Some((value, _)) => serde_json::from_value(value)
            .map_err(|_| invalid_data("ledger rule board is malformed")),
        None => Ok(RuleBoard::default()),
    }
}

fn store_rules(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    frame_id: FrameId,
    rules: &RuleBoard,
    at_ms: u64,
) -> io::Result<()> {
    let key = frame_key(conversation_id, frame_id)?;
    let value =
        serde_json::to_value(rules).map_err(|_| invalid_data("rule board cannot be encoded"))?;
    write_doc(
        database,
        transaction,
        RULE_BOARD_NAMESPACE,
        &key,
        &value,
        at_ms,
    )
}

fn load_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
) -> io::Result<FrameHead> {
    let key = frame_key(&owner.conversation_id, owner.frame_id)?;
    match read_doc(database, transaction, HEAD_NAMESPACE, &key)? {
        Some((value, _)) => serde_json::from_value(value)
            .map_err(|_| invalid_data("ledger frame head is malformed")),
        None => Ok(FrameHead::default()),
    }
}

fn store_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    head: &FrameHead,
    at_ms: u64,
) -> io::Result<()> {
    let key = frame_key(&owner.conversation_id, owner.frame_id)?;
    let value =
        serde_json::to_value(head).map_err(|_| invalid_data("frame head cannot be encoded"))?;
    write_doc(database, transaction, HEAD_NAMESPACE, &key, &value, at_ms)
}

fn store_span(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    span: &SpanRecord,
    at_ms: u64,
) -> io::Result<()> {
    let logical = span_key(&owner.conversation_id, owner.frame_id, span.seq_no)?;
    let value = serde_json::to_value(span).map_err(|_| invalid_data("span cannot be encoded"))?;
    write_doc(
        database,
        transaction,
        SPAN_NAMESPACE,
        &logical,
        &value,
        at_ms,
    )?;
    // The inline metadata row is the reconciliation projection.
    let meta = SpanMeta::from_span(span);
    let value =
        serde_json::to_value(&meta).map_err(|_| invalid_data("span meta cannot be encoded"))?;
    write_doc(
        database,
        transaction,
        SPAN_META_NAMESPACE,
        &logical,
        &value,
        at_ms,
    )
}

fn read_span(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    seq_no: SeqNo,
) -> io::Result<Option<SpanRecord>> {
    let logical = span_key(&owner.conversation_id, owner.frame_id, seq_no)?;
    match read_doc(database, transaction, SPAN_NAMESPACE, &logical)? {
        Some((value, _)) => serde_json::from_value(value)
            .map(Some)
            .map_err(|_| invalid_data("span record is malformed")),
        None => Ok(None),
    }
}

fn read_spans_range(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    seq_start: SeqNo,
    seq_end: SeqNo,
) -> io::Result<Vec<SpanRecord>> {
    if seq_end < seq_start {
        return Ok(Vec::new());
    }
    let prefix = frame_prefix(&owner.conversation_id, owner.frame_id)?;
    let logical_start = format!("{prefix}{seq_start:016x}");
    let logical_end = format!("{prefix}{:016x}", seq_end.saturating_add(1));
    let mut spans = Vec::new();
    for (_, value) in scan_doc_range(
        database,
        transaction,
        SPAN_NAMESPACE,
        &logical_start,
        &logical_end,
        MAX_SPAN_BYTES,
    )? {
        spans.push(
            serde_json::from_value(value).map_err(|_| invalid_data("span record is malformed"))?,
        );
    }
    Ok(spans)
}

fn read_span_metas_range(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    seq_start: SeqNo,
    seq_end: SeqNo,
) -> io::Result<Vec<SpanMeta>> {
    if seq_end < seq_start {
        return Ok(Vec::new());
    }
    let prefix = frame_prefix(&owner.conversation_id, owner.frame_id)?;
    let (prefix_start, prefix_end) =
        record_prefix_range(transaction, SPAN_META_NAMESPACE, &prefix)?;
    let start = if seq_start <= 1 {
        prefix_start
    } else {
        let logical_start = format!("{prefix}{seq_start:016x}");
        record_entity(transaction, SPAN_META_NAMESPACE, &logical_start)?
    };
    let end = if seq_end == u64::MAX {
        prefix_end
    } else {
        let logical_end = format!("{prefix}{:016x}", seq_end.saturating_add(1));
        record_entity(transaction, SPAN_META_NAMESPACE, &logical_end)?
    };
    let mut metas = Vec::new();
    for (_, value) in scan_docs(
        database,
        transaction,
        SPAN_META_NAMESPACE,
        &start,
        &end,
        SPAN_META_MAX_BYTES,
    )? {
        let meta: SpanMeta = serde_json::from_value(value)
            .map_err(|_| invalid_data("span metadata is malformed"))?;
        if meta.seq_no >= seq_start && meta.seq_no <= seq_end {
            metas.push(meta);
        }
    }
    metas.sort_by_key(|meta| meta.seq_no);
    Ok(metas)
}

/// All span metadata of one frame at or above `seq_after`, grouped by
/// `TurnGroupId`. It reads only inline rows, never a tool body.
fn read_groups_after(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    seq_after: SeqNo,
) -> io::Result<Vec<TurnGroupSummary>> {
    let metas = read_span_metas_range(
        database,
        transaction,
        owner,
        seq_after.saturating_add(1),
        u64::MAX,
    )?;
    let mut groups: Vec<TurnGroupSummary> = Vec::new();
    for meta in metas {
        match groups.last_mut() {
            Some(group) if group.group_id == meta.turn_group_id => {
                group.last_seq = meta.seq_no;
                group.spans.push(meta.header());
            }
            _ => groups.push(TurnGroupSummary {
                group_id: meta.turn_group_id,
                first_seq: meta.seq_no,
                last_seq: meta.seq_no,
                spans: vec![meta.header()],
            }),
        }
    }
    Ok(groups)
}

// ---------------------------------------------------------------------------
// Search terms and passive recall
// ---------------------------------------------------------------------------

fn is_stopword(term: &str) -> bool {
    matches!(
        term,
        "the"
            | "and"
            | "for"
            | "that"
            | "with"
            | "this"
            | "from"
            | "what"
            | "when"
            | "where"
            | "which"
            | "have"
            | "has"
            | "had"
            | "was"
            | "were"
            | "are"
            | "been"
            | "being"
            | "will"
            | "would"
            | "could"
            | "should"
            | "into"
            | "about"
            | "after"
            | "before"
            | "under"
            | "over"
            | "between"
            | "through"
            | "there"
            | "their"
            | "they"
            | "them"
            | "then"
            | "than"
            | "your"
            | "you"
            | "our"
            | "not"
            | "but"
            | "can"
            | "all"
            | "any"
            | "some"
            | "more"
            | "most"
            | "also"
            | "just"
            | "only"
            | "very"
            | "does"
            | "did"
            | "done"
            | "make"
            | "made"
            | "true"
            | "false"
            | "null"
            | "none"
            | "的是"
            | "这个"
            | "那个"
            | "可以"
            | "没有"
            | "已经"
            | "如果"
            | "因为"
            | "所以"
            | "但是"
            | "然后"
            | "需要"
            | "我们"
            | "你们"
            | "他们"
            | "一个"
            | "一下"
            | "这里"
            | "那里"
            | "怎么"
            | "什么"
    )
}

fn push_term(output: &mut Vec<String>, seen: &mut BTreeSet<String>, term: String, limit: usize) {
    if output.len() >= limit {
        return;
    }
    let term = term.to_lowercase();
    if term.len() >= 2
        && term.len() <= MAX_TERM_BYTES
        && !is_stopword(&term)
        && seen.insert(term.clone())
    {
        output.push(term);
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut ascii_terms = Vec::new();
    let mut ascii_seen = BTreeSet::new();
    let mut run = String::new();
    for character in text.chars() {
        if character.is_ascii_alphanumeric() || character == '_' {
            run.push(character);
        } else if !run.is_empty() {
            if run.chars().count() >= 3 {
                push_term(
                    &mut ascii_terms,
                    &mut ascii_seen,
                    run.clone(),
                    MAX_TERMS_PER_TEXT,
                );
            }
            run.clear();
        }
    }
    if run.chars().count() >= 3 {
        push_term(&mut ascii_terms, &mut ascii_seen, run, MAX_TERMS_PER_TEXT);
    }
    // CJK text has no spaces: extract non-ASCII character bigrams in a
    // dedicated bucket so long ASCII identifiers never starve CJK terms.
    let mut cjk_terms = Vec::new();
    let mut cjk_seen = BTreeSet::new();
    let mut wide = String::new();
    for character in text.chars() {
        if character.is_ascii() || !character.is_alphanumeric() {
            if wide.chars().count() >= 2 {
                let chars: Vec<char> = wide.chars().collect();
                for window in chars.windows(2) {
                    push_term(
                        &mut cjk_terms,
                        &mut cjk_seen,
                        window.iter().collect(),
                        MAX_TERMS_PER_TEXT,
                    );
                }
            }
            wide.clear();
        } else {
            wide.push(character);
        }
    }
    if wide.chars().count() >= 2 {
        let chars: Vec<char> = wide.chars().collect();
        for window in chars.windows(2) {
            push_term(
                &mut cjk_terms,
                &mut cjk_seen,
                window.iter().collect(),
                MAX_TERMS_PER_TEXT,
            );
        }
    }
    let half = MAX_TERMS_PER_TEXT / 2;
    let ascii_take = ascii_terms
        .len()
        .min(half + half.saturating_sub(cjk_terms.len()));
    let cjk_take = cjk_terms
        .len()
        .min(MAX_TERMS_PER_TEXT.saturating_sub(ascii_take));
    let mut combined = BTreeSet::new();
    for term in ascii_terms.into_iter().take(ascii_take) {
        combined.insert(term);
    }
    for term in cjk_terms.into_iter().take(cjk_take) {
        combined.insert(term);
    }
    combined.into_iter().collect()
}

fn term_prefix(conversation_id: &str, frame_id: FrameId, term: &str) -> io::Result<String> {
    Ok(format!(
        "{}s{:04x}{term}",
        frame_prefix(conversation_id, frame_id)?,
        term.len()
    ))
}

fn index_span_terms(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    span: &SpanRecord,
) -> io::Result<()> {
    let mut text = span.content_text.clone();
    for call in &span.tool_calls {
        text.push(' ');
        text.push_str(&call.name);
        text.push(' ');
        text.push_str(&call.arguments_l1_json);
    }
    for term in tokenize(&text) {
        let logical = format!(
            "{}{:016x}",
            term_prefix(&owner.conversation_id, owner.frame_id, &term)?,
            span.seq_no
        );
        let key = record_entity(transaction, SPAN_TERM_NAMESPACE, &logical)?;
        database.entity_put(transaction, key, TERM_ROW_VALUE.to_vec())?;
    }
    Ok(())
}

/// Finds older spans whose text shares a term with the new user message. The
/// ledger index is authoritative here: it is written in the same transaction
/// as the span, so a hit can never name an uncommitted record.
fn collect_passive_candidates(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    text: &str,
    l1_start_group: TurnGroupId,
) -> io::Result<Vec<SpanRecord>> {
    // Score by distinct matching terms, scanning newest-first so high-frequency
    // terms surface recent archived evidence instead of stalling on the first
    // 200 oldest rows of an ultra-long conversation.
    let mut scores: BTreeMap<SeqNo, u32> = BTreeMap::new();
    for term in tokenize(text) {
        let prefix = term_prefix(&owner.conversation_id, owner.frame_id, &term)?;
        let (start, end) = record_prefix_range(transaction, SPAN_TERM_NAMESPACE, &prefix)?;
        let rows =
            database.entity_scan_reverse(transaction, &start, &end, MAX_PASSIVE_CANDIDATES)?;
        let mut seen = BTreeSet::new();
        for (key, _) in rows {
            let raw = key.key_bytes();
            if raw.len() < 16 {
                continue;
            }
            let suffix = std::str::from_utf8(&raw[raw.len() - 16..]).unwrap_or("");
            if let Ok(seq) = u64::from_str_radix(suffix, 16) {
                if seen.insert(seq) {
                    *scores.entry(seq).or_insert(0) += 1;
                }
            }
        }
    }
    let mut ranked: Vec<(SeqNo, u32)> = scores.into_iter().collect();
    ranked.sort_by_key(|(seq, score)| (std::cmp::Reverse(*score), std::cmp::Reverse(*seq)));
    let mut recalled = Vec::new();
    for (seq, _) in ranked.into_iter().take(MAX_PASSIVE_RECALLED * 4) {
        if let Some(span) = read_span(database, transaction, owner, seq)? {
            if span.turn_group_id < l1_start_group {
                recalled.push(span);
            }
            if recalled.len() >= MAX_PASSIVE_RECALLED {
                break;
            }
        }
    }
    recalled.sort_by_key(|span| span.seq_no);
    Ok(recalled)
}

// ---------------------------------------------------------------------------
// Archive token accounting and deterministic sync seals
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EraInfo {
    era_id: u64,
    end_seq: SeqNo,
    token_cost: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EpisodeInfo {
    episode_id: u64,
    end_seq: SeqNo,
    token_cost: u32,
}

/// Immutable snapshot of the archive blocks a single reconcile may consult.
/// Loading it once removes the two-storage-scan-per-call pattern and lets the
/// watermarks and the archive token estimate share one mutable transaction.
#[derive(Debug, Clone, Default)]
struct ArchiveIndex {
    eras: Vec<EraInfo>,
    episodes: Vec<EpisodeInfo>,
}

impl ArchiveIndex {
    fn breakdown(&self, meta: &FrameMeta) -> ArchiveTokenBreakdown {
        let mut breakdown = ArchiveTokenBreakdown::default();
        for era in &self.eras {
            if era.era_id > meta.evicted_era_upto && era.era_id <= meta.projected_era_id_upto {
                breakdown.era_tokens = breakdown.era_tokens.saturating_add(era.token_cost);
            }
        }
        for episode in &self.episodes {
            if episode.episode_id > meta.projected_era_covered_ep
                && episode.end_seq <= meta.projected_sealed_seq
            {
                breakdown.episode_tokens =
                    breakdown.episode_tokens.saturating_add(episode.token_cost);
            }
        }
        breakdown
    }

    fn era_end(&self, era_id: u64) -> Option<SeqNo> {
        self.eras
            .iter()
            .find(|era| era.era_id == era_id)
            .map(|era| era.end_seq)
    }
}

fn load_archive_index(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    meta: &FrameMeta,
) -> io::Result<ArchiveIndex> {
    let prefix = frame_prefix(&owner.conversation_id, owner.frame_id)?;
    let mut index = ArchiveIndex::default();
    if meta.latest_era_id > meta.evicted_era_upto {
        let start = format!("{prefix}{:016x}", meta.evicted_era_upto.saturating_add(1));
        let end = format!("{prefix}{:016x}", meta.latest_era_id.saturating_add(1));
        for (_, value) in scan_doc_range(
            database,
            transaction,
            ERA_NAMESPACE,
            &start,
            &end,
            1024 * 1024,
        )? {
            let era: EraBlock = serde_json::from_value(value)
                .map_err(|_| invalid_data("ledger era is malformed"))?;
            index.eras.push(EraInfo {
                era_id: era.era_id,
                end_seq: era.covered_seq_range.1,
                token_cost: era.token_cost,
            });
        }
    }
    if meta.latest_episode_id > meta.projected_era_covered_ep {
        let start = format!(
            "{prefix}{:016x}",
            meta.projected_era_covered_ep.saturating_add(1)
        );
        let end = format!("{prefix}{:016x}", meta.latest_episode_id.saturating_add(1));
        let mut found: BTreeMap<u64, EpisodeInfo> = BTreeMap::new();
        for (_, value) in scan_doc_range(
            database,
            transaction,
            EPISODE_NAMESPACE,
            &start,
            &end,
            1024 * 1024,
        )? {
            let episode: EpisodeBlock = serde_json::from_value(value)
                .map_err(|_| invalid_data("ledger episode is malformed"))?;
            found.insert(
                episode.episode_id,
                EpisodeInfo {
                    episode_id: episode.episode_id,
                    end_seq: episode.covered_seq_range.1,
                    token_cost: episode.token_cost,
                },
            );
        }
        index.episodes = found.into_values().collect();
    }
    Ok(index)
}

/// Read-only bridge for a conversation whose only compacted history is a
/// legacy `compaction_archive` snapshot: the newest summary becomes
/// `EpisodeBlock #0` with `covered_seq_range = (0, 0)`. Nothing is written,
/// so the first modern seal still starts at episode 1.
fn legacy_episode_zero(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
) -> io::Result<Option<EpisodeBlock>> {
    if owner.frame_id.0 != 0 {
        return Ok(None);
    }
    let request = crate::compaction_archive::ListRequest {
        conversation_id: owner.conversation_id.clone(),
        archive_scope: String::new(),
        limit: 1,
    };
    let response = match crate::compaction_archive::list(database, transaction, &request) {
        Ok(response) => response,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    let parsed: Value = serde_json::from_slice(&response)
        .map_err(|_| invalid_data("legacy archive list is malformed"))?;
    let Some(summary) = parsed
        .get("archives")
        .and_then(Value::as_array)
        .and_then(|archives| archives.first())
        .and_then(|archive| archive.get("summary"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
    else {
        return Ok(None);
    };
    let narrative = utf8_prefix_by_bytes(summary, 3200).trim_end().to_owned();
    Ok(Some(EpisodeBlock {
        episode_id: 0,
        frame_id: owner.frame_id,
        covered_seq_range: (0, 0),
        token_cost: calibrated_token_count(&narrative).saturating_add(24),
        objective_narrative: narrative,
        pinned_decisions: Vec::new(),
        rejected_alternatives: Vec::new(),
        touched_files_and_symbols: Vec::new(),
        unresolved_threads: Vec::new(),
        anchor_terms: Vec::new(),
        origin: ArchiveOrigin::AsyncModelSummary,
    }))
}

/// One-time read-only import of the legacy `working_facts_v1` document into
/// the frame's `RuleBoard`. The old Python composer re-hashed files every turn;
/// the native ledger reads the facts once, at cold-resume settlement, and
/// freezes them through the normal anchored snapshot. No second store is
/// created and no fact is mutated.
fn migrate_working_facts_into_rules(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    at_ms: u64,
) -> io::Result<()> {
    if owner.frame_id.0 != 0 {
        return Ok(());
    }
    let rules_key = frame_key(&owner.conversation_id, owner.frame_id)?;
    if read_doc(database, transaction, RULE_BOARD_NAMESPACE, &rules_key)?.is_some() {
        return Ok(());
    }
    let tenant = transaction.tenant_id().to_string();
    let mut found = None;
    for tenant_value in [json!(tenant), Value::Null] {
        let tuple = json!([owner.owner_user_id, tenant_value, owner.conversation_id]);
        let digest = {
            let encoded = serde_json::to_string(&tuple)
                .map_err(|_| invalid_data("working facts key cannot be encoded"))?;
            let digest = Sha256::digest(encoded.as_bytes());
            let mut hex = String::with_capacity(64);
            for byte in digest {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
            }
            hex
        };
        let record_key = versioned_document::record_key(
            transaction.tenant_id(),
            owner.owner_user_id,
            "working_facts_v1",
            &digest,
        )?;
        if let Some(row) = versioned_document::get_value_with_version(
            database,
            transaction,
            &record_key,
            "working_facts_v1",
            &digest,
        )? {
            found = Some(row);
            break;
        }
    }
    let Some((bytes, _)) = found else {
        return Ok(());
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| invalid_data("working facts document is malformed"))?;
    if value.get("conversationId").and_then(Value::as_str) != Some(owner.conversation_id.as_str()) {
        return Ok(());
    }
    let Some(facts) = value.get("facts").and_then(Value::as_object) else {
        return Ok(());
    };
    let mut board = RuleBoard::default();
    for (id, fact) in facts {
        let Some(fact) = fact.as_object() else {
            continue;
        };
        if fact.get("active").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        if matches!(
            fact.get("status").and_then(Value::as_str),
            Some("withdrawn" | "unavailable")
        ) {
            continue;
        }
        let Some(text) = fact.get("text").and_then(Value::as_str) else {
            continue;
        };
        let raw_key = format!(
            "wf-{}",
            id.chars()
                .map(|character| {
                    let lower = character.to_ascii_lowercase();
                    if lower.is_ascii_lowercase()
                        || lower.is_ascii_digit()
                        || matches!(lower, '_' | '.' | '-')
                    {
                        lower
                    } else {
                        '-'
                    }
                })
                .take(60)
                .collect::<String>()
        );
        let value = utf8_prefix_by_bytes(text.trim(), 256).trim_end();
        if value.is_empty() {
            continue;
        }
        if board.mutate(&raw_key, Some(value.to_owned()), 0) && board.entries.len() >= 128 {
            break;
        }
    }
    if !board.entries.is_empty() {
        store_rules(
            database,
            transaction,
            &owner.conversation_id,
            owner.frame_id,
            &board,
            at_ms,
        )?;
    }
    Ok(())
}

fn store_episode(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    episode: &EpisodeBlock,
    at_ms: u64,
) -> io::Result<()> {
    let logical = format!(
        "{}{:016x}",
        frame_prefix(&owner.conversation_id, owner.frame_id)?,
        episode.episode_id
    );
    let value =
        serde_json::to_value(episode).map_err(|_| invalid_data("episode cannot be encoded"))?;
    write_doc(
        database,
        transaction,
        EPISODE_NAMESPACE,
        &logical,
        &value,
        at_ms,
    )?;
    mirror_episode_archive(database, transaction, owner, episode, at_ms)
}

fn store_era(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    era: &EraBlock,
    at_ms: u64,
) -> io::Result<()> {
    let logical = format!(
        "{}{:016x}",
        frame_prefix(&owner.conversation_id, owner.frame_id)?,
        era.era_id
    );
    let value = serde_json::to_value(era).map_err(|_| invalid_data("era cannot be encoded"))?;
    write_doc(
        database,
        transaction,
        ERA_NAMESPACE,
        &logical,
        &value,
        at_ms,
    )
}

fn read_episode(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    episode_id: u64,
) -> io::Result<Option<EpisodeBlock>> {
    let logical = format!(
        "{}{:016x}",
        frame_prefix(&owner.conversation_id, owner.frame_id)?,
        episode_id
    );
    match read_doc(database, transaction, EPISODE_NAMESPACE, &logical)? {
        Some((value, _)) => serde_json::from_value(value)
            .map(Some)
            .map_err(|_| invalid_data("ledger episode is malformed")),
        None => Ok(None),
    }
}

/// Mirrors the episode into the existing immutable compaction archive so the
/// frontend compaction viewer and `compaction_search_source` keep working
/// without a second archive owner. The ledger remains authoritative: an
/// absent conversation header (an offline or sub-frame ledger) is not a
/// reason to fail a seal.
fn mirror_episode_archive(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    episode: &EpisodeBlock,
    at_ms: u64,
) -> io::Result<()> {
    let archive_id = format!(
        "ledger-ep-{}",
        short_identity(&format!(
            "{}:{}:{}",
            owner.conversation_id, owner.frame_id.0, episode.episode_id
        ))
    );
    let mut messages = Vec::new();
    let metas = read_span_metas_range(
        database,
        transaction,
        owner,
        episode.covered_seq_range.0,
        episode.covered_seq_range.1,
    )?;
    for span_meta in metas {
        let role = match span_meta.role {
            SpanRole::User => "user",
            SpanRole::Assistant => "assistant",
            SpanRole::SubFrameReceipt { .. } => "user",
            SpanRole::ToolResult { .. } => "tool",
        };
        let stub = if let Some(preview) = &span_meta.l1_preview {
            preview.l1_stub_text.clone()
        } else if let Some(span) = read_span(database, transaction, owner, span_meta.seq_no)? {
            span.l1_stub_text
        } else {
            continue;
        };
        messages.push(json!({
            "role": role,
            "content": utf8_prefix_by_bytes(&stub, 4096),
        }));
        if messages.len() >= 256 {
            break;
        }
    }
    let messages_json = serde_json::to_vec(&Value::Array(messages))
        .map_err(|_| invalid_data("archive mirror messages cannot be encoded"))?;
    if messages_json.len() > MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES {
        return Ok(());
    }
    let receipt_json = serde_json::to_vec(&json!({
        "schema_version": "tofu.episode-seal/v1",
        "episode_id": episode.episode_id,
        "origin": match episode.origin {
            ArchiveOrigin::AsyncModelSummary => "async_model_summary",
            ArchiveOrigin::DeterministicFallback => "deterministic_fallback",
        },
        "covered_seq_range": [episode.covered_seq_range.0, episode.covered_seq_range.1],
    }))
    .map_err(|_| invalid_data("archive mirror receipt cannot be encoded"))?;
    let request = crate::compaction_archive::CreateRequest {
        archive_id: archive_id.clone(),
        conversation_id: owner.conversation_id.clone(),
        archive_scope: String::new(),
        messages_json,
        summary: episode.objective_narrative.clone(),
        receipt_json,
        trigger: "episode_seal".to_owned(),
        task_id: String::new(),
        round_num: episode.episode_id,
        model: String::new(),
        tokens_before: 0,
        tokens_after: u64::from(episode.token_cost),
        msgs_before: 0,
        msgs_after: 0,
        reason: "unified_ledger".to_owned(),
        created_at_ms: at_ms.max(1),
        committed_at_ms: at_ms.max(1),
    };
    match crate::compaction_archive::create(database, transaction, &request) {
        Ok(_) => Ok(()),
        // The archive is a compatibility mirror, never the ledger authority:
        // an absent header, a full legacy archive collection or a size bound
        // must not block a seal that is otherwise durable.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || crate::resource_exhaustion::is_refusal(&error) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn short_identity(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-db:ledger-archive-mirror:v1\0");
    hasher.update(value.as_bytes());
    let digest = hasher.finalize();
    let mut encoded = String::with_capacity(40);
    for byte in &digest[..20] {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn apply_sync_fallbacks(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    meta: &mut FrameMeta,
    outcome: &ReconcileOutcome,
    archive: &mut ArchiveIndex,
    at_ms: u64,
) -> io::Result<()> {
    let episode_ranges = &outcome.sync_fallback_episode_ranges;
    if !episode_ranges.is_empty() {
        let first_id = meta
            .latest_episode_id
            .saturating_sub(episode_ranges.len() as u64 - 1);
        for (offset, (start_seq, end_seq)) in episode_ranges.iter().enumerate() {
            let spans = read_spans_range(database, transaction, owner, *start_seq, *end_seq)?;
            if spans.is_empty() {
                continue;
            }
            let episode_id = first_id.saturating_add(offset as u64);
            let episode = synthesize_deterministic_episode(
                episode_id,
                owner.frame_id,
                (*start_seq, *end_seq),
                &spans,
            );
            store_episode(database, transaction, owner, &episode, at_ms)?;
            archive.episodes.push(EpisodeInfo {
                episode_id,
                end_seq: *end_seq,
                token_cost: episode.token_cost,
            });
        }
    }
    let era_ranges = &outcome.sync_fallback_era_ranges;
    if !era_ranges.is_empty() {
        let first_id = meta
            .latest_era_id
            .saturating_sub(era_ranges.len() as u64 - 1);
        for (offset, (start_ep, end_ep)) in era_ranges.iter().enumerate() {
            let mut episodes = Vec::new();
            for episode_id in *start_ep..=*end_ep {
                if let Some(episode) = read_episode(database, transaction, owner, episode_id)? {
                    episodes.push(episode);
                }
            }
            let era_id = first_id.saturating_add(offset as u64);
            let era = synthesize_deterministic_era(
                era_id,
                owner.frame_id,
                (*start_ep, *end_ep),
                &episodes,
            );
            store_era(database, transaction, owner, &era, at_ms)?;
            archive.eras.push(EraInfo {
                era_id,
                end_seq: era.covered_seq_range.1,
                token_cost: era.token_cost,
            });
        }
    }
    archive.episodes.sort_by_key(|episode| episode.episode_id);
    archive.eras.sort_by_key(|era| era.era_id);
    Ok(())
}

// ---------------------------------------------------------------------------
// Append
// ---------------------------------------------------------------------------

fn build_span(
    owner: &LedgerOwner,
    seq_no: SeqNo,
    group_id: TurnGroupId,
    incoming: &IncomingSpan,
    group_calls: &BTreeMap<String, String>,
    created_at_ms: u64,
) -> io::Result<SpanRecord> {
    let content_sha256: [u8; 32] = Sha256::digest(incoming.content_text.as_bytes()).into();
    let tool_calls: Vec<ToolCallSpec> = incoming
        .tool_calls
        .iter()
        .map(|call| ToolCallSpec {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
            arguments_l1_json: compact_tool_arguments_json(&call.arguments_json, seq_no),
        })
        .collect();
    let l1_stub_text = build_l1_content_stub(
        seq_no,
        &incoming.role,
        &incoming.content_text,
        &content_sha256,
    );
    let lineage_key = match &incoming.role {
        SpanRole::ToolResult {
            tool_call_id,
            tool_name,
            is_error,
        } => {
            let arguments = incoming
                .tool_arguments_json
                .as_deref()
                .or_else(|| group_calls.get(tool_call_id).map(String::as_str))
                .unwrap_or("");
            derive_lineage_key(tool_name, arguments, *is_error)
        }
        _ => LineageKey::None,
    };
    let (raw_token_cost, l1_token_cost) = compute_dual_span_token_costs(
        &incoming.content_text,
        incoming.l0_recalled_attachment.as_deref(),
        &l1_stub_text,
        &incoming.reasoning_blocks,
        &tool_calls,
        calibrated_token_count,
    );
    Ok(SpanRecord {
        owner_user_id: owner.owner_user_id,
        seq_no,
        frame_id: owner.frame_id,
        turn_group_id: group_id,
        role: incoming.role.clone(),
        reasoning_blocks: incoming.reasoning_blocks.clone(),
        content_text: incoming.content_text.clone(),
        content_bytes: None,
        images: incoming.images.clone(),
        videos: incoming.videos.clone(),
        l0_recalled_attachment: incoming.l0_recalled_attachment.clone(),
        content_sha256,
        tool_calls,
        lineage_key,
        raw_token_cost,
        l1_stub_text,
        l1_token_cost,
        created_at_ms,
    })
}

#[derive(Debug, Clone, Copy)]
struct AppendSettings {
    created_at_ms: u64,
    b_hist_tokens: u32,
    policy: LoopProjectionPolicy,
}

fn append_spans(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request_owner: &LedgerOwner,
    group_id: Option<u64>,
    incoming_spans: &[IncomingSpan],
    settings: AppendSettings,
) -> io::Result<Value> {
    let at_ms = now_ms(settings.created_at_ms);
    let b_hist_tokens = settings.b_hist_tokens;
    let policy = settings.policy;
    let mut meta = load_meta(database, transaction, request_owner)?;
    let mut head = load_head(database, transaction, request_owner)?;
    let rules = load_rules(
        database,
        transaction,
        &request_owner.conversation_id,
        request_owner.frame_id,
    )?;
    let group_id = match group_id {
        Some(group_id) if group_id == head.next_group => group_id,
        Some(_) => return Err(invalid_input("turn_group_id")),
        None => head.next_group,
    };
    let group = TurnGroupId(group_id);

    // Tool-result lineage needs the assistant call arguments of the same
    // round; a caller may also pass them explicitly.
    let mut group_calls = BTreeMap::new();
    for incoming in incoming_spans {
        for call in &incoming.tool_calls {
            group_calls.insert(call.id.clone(), call.arguments_json.clone());
        }
    }

    let mut seq_no = head.next_seq.max(1);
    let mut built = Vec::with_capacity(incoming_spans.len());
    for incoming in incoming_spans {
        let mut span = build_span(request_owner, seq_no, group, incoming, &group_calls, at_ms)?;
        if matches!(span.role, SpanRole::User)
            && policy.enable_passive_recall
            && policy.passive_recall_max_bytes > 0
        {
            let recalled = collect_passive_candidates(
                database,
                transaction,
                request_owner,
                &span.content_text,
                meta.saved_l0_start_group,
            )?;
            span.l0_recalled_attachment =
                build_passive_recall_attachment(&recalled, policy.passive_recall_max_bytes);
            let (raw, l1) = compute_dual_span_token_costs(
                &span.content_text,
                span.l0_recalled_attachment.as_deref(),
                &span.l1_stub_text,
                &span.reasoning_blocks,
                &span.tool_calls,
                calibrated_token_count,
            );
            span.raw_token_cost = raw;
            span.l1_token_cost = l1;
        }
        built.push(span);
        seq_no = seq_no.saturating_add(1);
    }
    let seq_start = built.first().map(|span| span.seq_no).unwrap_or(0);
    let seq_end = built.last().map(|span| span.seq_no).unwrap_or(0);
    for span in &built {
        store_span(database, transaction, request_owner, span, at_ms)?;
        index_span_terms(database, transaction, request_owner, span)?;
        if let SpanRole::SubFrameReceipt { child_frame } = span.role {
            record_subframe_receipt_index(database, transaction, request_owner, child_frame)?;
        }
    }

    head.next_seq = seq_no;
    head.next_group = head.next_group.max(group_id).saturating_add(1);
    store_head(database, transaction, request_owner, &head, at_ms)?;

    let groups = read_groups_after(
        database,
        transaction,
        request_owner,
        meta.projected_sealed_seq,
    )?;
    let mut archive = load_archive_index(database, transaction, request_owner, &meta)?;
    let outcome = reconcile_watermarks_on_commit(
        &mut meta,
        &rules,
        &groups,
        |meta| archive.breakdown(meta),
        |era_id| archive.era_end(era_id),
        b_hist_tokens,
        &policy,
    );
    apply_sync_fallbacks(
        database,
        transaction,
        request_owner,
        &mut meta,
        &outcome,
        &mut archive,
        at_ms,
    )?;
    // A synchronous era persisted after the first eviction pass can now move
    // `evicted_seq_upto`; re-checking never invents `seq=1..=0`.
    let archive_cap = ((b_hist_tokens as f64) * (policy.archive_budget_ratio as f64)) as u32;
    evict_excess_eras(
        &mut meta,
        archive_cap,
        0,
        &mut |meta| archive.breakdown(meta),
        &mut |era_id| archive.era_end(era_id),
    );
    reclaim_cold_horizon_span_blobs(database, transaction, request_owner, &mut meta)?;
    store_meta(database, transaction, request_owner, &meta, at_ms)?;

    Ok(json!({
        "seq_start": seq_start,
        "seq_end": seq_end,
        "turn_group_id": group_id,
        "saved_l0_start_group": meta.saved_l0_start_group.0,
        "latest_sealed_seq": meta.latest_sealed_seq,
        "latest_episode_id": meta.latest_episode_id,
        "latest_era_id": meta.latest_era_id,
        "soft_seal_ticket": outcome.soft_seal_ticket,
        "era_rollup_ticket": outcome.era_rollup_ticket,
        "sync_fallback_episode_ranges": outcome.sync_fallback_episode_ranges,
        "sync_fallback_era_ranges": outcome.sync_fallback_era_ranges,
    }))
}

// ---------------------------------------------------------------------------
// Seal
// ---------------------------------------------------------------------------

fn clip_string_list(value: Option<&Value>, max_items: usize, max_bytes: usize) -> Vec<String> {
    let Some(array) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut output = Vec::new();
    for item in array {
        if output.len() >= max_items {
            break;
        }
        let Some(text) = item.as_str() else {
            continue;
        };
        let clipped = utf8_prefix_by_bytes(text.trim(), max_bytes).trim_end();
        if !clipped.is_empty() && seen.insert(clipped.to_lowercase()) {
            output.push(clipped.to_owned());
        }
    }
    output
}

fn episode_from_payload(
    payload: &Value,
    episode_id: u64,
    owner: &LedgerOwner,
    covered: (SeqNo, SeqNo),
) -> io::Result<EpisodeBlock> {
    let object = payload
        .as_object()
        .ok_or_else(|| invalid_input("episode_payload"))?;
    if object.get("schema_version").and_then(Value::as_str) != Some("tofu.episode-seal/v1") {
        return Err(invalid_input("episode_payload.schema_version"));
    }
    let start = object
        .get("covered_seq_start")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_input("episode_payload.covered_seq_start"))?;
    let end = object
        .get("covered_seq_end")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_input("episode_payload.covered_seq_end"))?;
    if (start, end) != covered {
        return Err(invalid_input("episode_payload.covered_seq_range"));
    }
    let narrative = object
        .get("objective_narrative")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_input("episode_payload.objective_narrative"))?;
    let narrative = utf8_prefix_by_bytes(narrative.trim(), 3200).trim_end();
    if narrative.is_empty() {
        return Err(invalid_input("episode_payload.objective_narrative"));
    }
    let pinned_decisions = clip_string_list(object.get("pinned_decisions"), 16, 400);
    let rejected_alternatives = clip_string_list(object.get("rejected_alternatives"), 12, 400);
    let touched_files_and_symbols =
        clip_string_list(object.get("touched_files_and_symbols"), 32, 256);
    let unresolved_threads = clip_string_list(object.get("unresolved_threads"), 12, 400);
    let anchor_terms = clip_string_list(object.get("anchor_terms"), 40, 80);
    let token_cost = calibrated_token_count(narrative)
        .saturating_add(
            pinned_decisions
                .iter()
                .chain(rejected_alternatives.iter())
                .chain(touched_files_and_symbols.iter())
                .chain(unresolved_threads.iter())
                .chain(anchor_terms.iter())
                .map(|item| calibrated_token_count(item))
                .fold(0u32, u32::saturating_add),
        )
        .saturating_add(24);
    Ok(EpisodeBlock {
        episode_id,
        frame_id: owner.frame_id,
        covered_seq_range: covered,
        objective_narrative: narrative.to_owned(),
        pinned_decisions,
        rejected_alternatives,
        touched_files_and_symbols,
        unresolved_threads,
        anchor_terms,
        token_cost,
        origin: ArchiveOrigin::AsyncModelSummary,
    })
}

fn era_from_payload(
    payload: &Value,
    era_id: u64,
    owner: &LedgerOwner,
    covered_episodes: (u64, u64),
    covered_seq_range: (SeqNo, SeqNo),
) -> io::Result<EraBlock> {
    let object = payload
        .as_object()
        .ok_or_else(|| invalid_input("era_payload"))?;
    if object.get("schema_version").and_then(Value::as_str) != Some("tofu.era-rollup/v1") {
        return Err(invalid_input("era_payload.schema_version"));
    }
    let start = object
        .get("covered_episode_start")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_input("era_payload.covered_episode_start"))?;
    let end = object
        .get("covered_episode_end")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_input("era_payload.covered_episode_end"))?;
    if (start, end) != covered_episodes {
        return Err(invalid_input("era_payload.covered_episode_range"));
    }
    let summary = object
        .get("macro_summary")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_input("era_payload.macro_summary"))?;
    let summary = utf8_prefix_by_bytes(summary.trim(), 3600).trim_end();
    if summary.is_empty() {
        return Err(invalid_input("era_payload.macro_summary"));
    }
    let global_milestones = clip_string_list(object.get("global_milestones"), 24, 320);
    let anchor_terms = clip_string_list(object.get("anchor_terms"), 48, 80);
    let token_cost = calibrated_token_count(summary)
        .saturating_add(
            global_milestones
                .iter()
                .chain(anchor_terms.iter())
                .map(|item| calibrated_token_count(item))
                .fold(0u32, u32::saturating_add),
        )
        .saturating_add(24);
    Ok(EraBlock {
        era_id,
        frame_id: owner.frame_id,
        covered_episode_range: covered_episodes,
        covered_seq_range,
        macro_summary: summary.to_owned(),
        global_milestones,
        anchor_terms,
        token_cost,
        origin: ArchiveOrigin::AsyncModelSummary,
    })
}

// ---------------------------------------------------------------------------
// Execute
// ---------------------------------------------------------------------------

impl LedgerOp {
    pub(crate) fn execute(
        &self,
        database: &AuthorityDatabase,
        transaction: &mut AuthorityTransaction,
    ) -> io::Result<Value> {
        match self {
            LedgerOp::AppendGroup(request) => append_spans(
                database,
                transaction,
                &request.owner,
                request.turn_group_id,
                &request.spans,
                AppendSettings {
                    created_at_ms: request.created_at_ms,
                    b_hist_tokens: request.b_hist_tokens,
                    policy: request.policy,
                },
            ),
            LedgerOp::CompileView(request) => {
                let meta = load_meta(database, transaction, &request.owner)?;
                let rules = load_rules(
                    database,
                    transaction,
                    &request.owner.conversation_id,
                    request.owner.frame_id,
                )?;
                let bounds = select_query_bounds(&meta, request.mode);
                let prefix = frame_prefix(&request.owner.conversation_id, request.owner.frame_id)?;
                let mut eras = Vec::new();
                if bounds.era_id_lte > bounds.era_id_gt {
                    let start = format!("{prefix}{:016x}", bounds.era_id_gt.saturating_add(1));
                    let end = format!("{prefix}{:016x}", bounds.era_id_lte.saturating_add(1));
                    for (_, value) in scan_doc_range(
                        database,
                        transaction,
                        ERA_NAMESPACE,
                        &start,
                        &end,
                        1024 * 1024,
                    )? {
                        eras.push(
                            serde_json::from_value(value)
                                .map_err(|_| invalid_data("ledger era is malformed"))?,
                        );
                    }
                }
                let mut episodes = Vec::new();
                if bounds.episode_id_gt < u64::MAX {
                    let start = format!("{prefix}{:016x}", bounds.episode_id_gt.saturating_add(1));
                    let end = format!("{prefix}ffffffffffffffff");
                    for (_, value) in scan_doc_range(
                        database,
                        transaction,
                        EPISODE_NAMESPACE,
                        &start,
                        &end,
                        1024 * 1024,
                    )? {
                        let episode: EpisodeBlock = serde_json::from_value(value)
                            .map_err(|_| invalid_data("ledger episode is malformed"))?;
                        if episode.covered_seq_range.1 <= bounds.episode_end_seq_lte {
                            episodes.push(episode);
                        }
                    }
                }
                if episodes.is_empty() && meta.latest_episode_id == 0 {
                    if let Some(legacy) =
                        legacy_episode_zero(database, transaction, &request.owner)?
                    {
                        episodes.push(legacy);
                    }
                }
                let metas = read_span_metas_range(
                    database,
                    transaction,
                    &request.owner,
                    bounds.active_span_seq_gt.saturating_add(1),
                    u64::MAX,
                )?;
                let last_user_wire_seq = metas
                    .iter()
                    .rfind(|span| {
                        matches!(span.role, SpanRole::User | SpanRole::SubFrameReceipt { .. })
                    })
                    .map(|span| span.seq_no)
                    .unwrap_or(0);
                let mut spans = Vec::with_capacity(metas.len());
                for span_meta in &metas {
                    let base_mode =
                        resolve_span_render_mode(&meta, span_meta.turn_group_id, span_meta.seq_no);
                    let render_mode = match (request.mode, base_mode) {
                        (CompileMode::ColdHandoff, SpanRenderMode::L0Verbatim) => {
                            SpanRenderMode::L1Stub
                        }
                        (_, resolved) => resolved,
                    };
                    let needs_reasoning = matches!(span_meta.role, SpanRole::Assistant)
                        && request.mode == CompileMode::Normal
                        && span_meta.seq_no > last_user_wire_seq;
                    let needs_full_span = render_mode == SpanRenderMode::L0Verbatim
                        || needs_reasoning
                        || (render_mode == SpanRenderMode::L1Stub
                            && span_meta.l1_preview.is_none());
                    if needs_full_span {
                        if let Some(full) =
                            read_span(database, transaction, &request.owner, span_meta.seq_no)?
                        {
                            spans.push(full);
                        }
                    } else {
                        spans.push(span_meta.to_inline_span_record(&request.owner));
                    }
                }
                let view = compile_view_readonly(
                    &request.system_prompt,
                    request.mode,
                    &meta,
                    &rules,
                    &eras,
                    &episodes,
                    &spans,
                );
                Ok(serde_json::to_value(&view)
                    .map_err(|_| invalid_data("compiled view cannot be encoded"))?)
            }
            LedgerOp::LoadSlice(request) => match &request.kind {
                LoadSliceKind::EpisodeSpans { seq_start, seq_end } => {
                    let metas = read_span_metas_range(
                        database,
                        transaction,
                        &request.owner,
                        *seq_start,
                        *seq_end,
                    )?;
                    let mut spans = Vec::with_capacity(metas.len());
                    for span_meta in &metas {
                        if span_meta.l1_preview.is_some() {
                            spans.push(span_meta.to_inline_span_record(&request.owner));
                        } else if let Some(full) =
                            read_span(database, transaction, &request.owner, span_meta.seq_no)?
                        {
                            spans.push(full);
                        }
                    }
                    let slice = build_episode_span_slice(&spans, LOAD_SLICE_MAX_BYTES);
                    Ok(serde_json::to_value(&slice)
                        .map_err(|_| invalid_data("episode slice cannot be encoded"))?)
                }
                LoadSliceKind::EraEpisodes {
                    episode_start,
                    episode_end,
                } => {
                    let mut episodes = Vec::new();
                    for episode_id in *episode_start..=*episode_end {
                        if let Some(episode) =
                            read_episode(database, transaction, &request.owner, episode_id)?
                        {
                            episodes.push(episode);
                        }
                    }
                    Ok(json!({ "episodes": episodes }))
                }
                LoadSliceKind::ArchiveSnapshot {
                    after_episode_id,
                    after_era_id,
                } => {
                    let meta = load_meta(database, transaction, &request.owner)?;
                    let rules = load_rules(
                        database,
                        transaction,
                        &request.owner.conversation_id,
                        request.owner.frame_id,
                    )?;
                    let mut episodes = Vec::new();
                    if meta.latest_episode_id > *after_episode_id {
                        let start = after_episode_id.saturating_add(1);
                        for episode_id in start..=meta.latest_episode_id {
                            if let Some(ep) =
                                read_episode(database, transaction, &request.owner, episode_id)?
                            {
                                episodes.push(ep);
                            }
                        }
                    } else if meta.latest_episode_id == 0 && *after_episode_id == 0 {
                        if let Some(legacy) =
                            legacy_episode_zero(database, transaction, &request.owner)?
                        {
                            episodes.push(legacy);
                        }
                    }
                    let mut eras = Vec::new();
                    if meta.latest_era_id > *after_era_id {
                        let prefix =
                            frame_prefix(&request.owner.conversation_id, request.owner.frame_id)?;
                        let start = format!("{prefix}{:016x}", after_era_id.saturating_add(1));
                        let end = format!("{prefix}{:016x}", meta.latest_era_id.saturating_add(1));
                        for (_, value) in scan_doc_range(
                            database,
                            transaction,
                            ERA_NAMESPACE,
                            &start,
                            &end,
                            1024 * 1024,
                        )? {
                            let era: EraBlock = serde_json::from_value(value)
                                .map_err(|_| invalid_data("ledger era is malformed"))?;
                            eras.push(era);
                        }
                    }
                    Ok(json!({
                        "episodes": episodes,
                        "eras": eras,
                        "rule_board": rules.active_snapshot(),
                        "rule_board_revision": rules.revision,
                        "latest_episode_id": meta.latest_episode_id,
                        "latest_era_id": meta.latest_era_id,
                    }))
                }
            },
            LedgerOp::SealEpisode(request) => {
                let at_ms = now_ms(request.created_at_ms);
                let mut meta = load_meta(database, transaction, &request.owner)?;
                if meta.latest_sealed_seq != request.expected_prev_sealed_seq {
                    return Err(stale_cas());
                }
                if request.covered_seq_range.1 <= meta.latest_sealed_seq
                    || request.covered_seq_range.0 != meta.latest_sealed_seq.saturating_add(1)
                {
                    return Err(stale_cas());
                }
                let groups = read_groups_after(
                    database,
                    transaction,
                    &request.owner,
                    request.expected_prev_sealed_seq,
                )?;
                let Some(first_group) = groups.first() else {
                    return Err(stale_cas());
                };
                if first_group.first_seq != request.covered_seq_range.0 {
                    return Err(stale_cas());
                }
                let covered_end = groups
                    .iter()
                    .find(|group| group.last_seq >= request.covered_seq_range.1)
                    .map(|group| group.last_seq)
                    .ok_or_else(|| invalid_input("covered_seq_range"))?;
                if covered_end != request.covered_seq_range.1 {
                    return Err(invalid_input("covered_seq_range"));
                }
                let episode_id = meta.latest_episode_id.saturating_add(1);
                let episode = if request.fallback_deterministic {
                    let spans = read_spans_range(
                        database,
                        transaction,
                        &request.owner,
                        request.covered_seq_range.0,
                        request.covered_seq_range.1,
                    )?;
                    if spans.is_empty() {
                        return Err(invalid_input("covered_seq_range"));
                    }
                    synthesize_deterministic_episode(
                        episode_id,
                        request.owner.frame_id,
                        request.covered_seq_range,
                        &spans,
                    )
                } else {
                    episode_from_payload(
                        request
                            .episode_payload
                            .as_ref()
                            .ok_or_else(|| invalid_input("episode_payload"))?,
                        episode_id,
                        &request.owner,
                        request.covered_seq_range,
                    )?
                };
                store_episode(database, transaction, &request.owner, &episode, at_ms)?;
                // Stage the completed async episode in `latest_*` without
                // moving `projected_sealed_seq`; `reconcile_watermarks_on_commit`
                // adopts it atomically on the next high-water sweep, hard
                // watermark, or cold-resume settlement so live prompt prefixes
                // stay cache-hot between sweeps.
                meta.latest_episode_id = episode_id;
                meta.latest_sealed_seq = request.covered_seq_range.1;
                let rules = load_rules(
                    database,
                    transaction,
                    &request.owner.conversation_id,
                    request.owner.frame_id,
                )?;
                let remaining = read_groups_after(
                    database,
                    transaction,
                    &request.owner,
                    meta.projected_sealed_seq,
                )?;
                let mut archive = load_archive_index(database, transaction, &request.owner, &meta)?;
                let outcome = reconcile_watermarks_on_commit(
                    &mut meta,
                    &rules,
                    &remaining,
                    |meta| archive.breakdown(meta),
                    |era_id| archive.era_end(era_id),
                    request.b_hist_tokens,
                    &request.policy,
                );
                apply_sync_fallbacks(
                    database,
                    transaction,
                    &request.owner,
                    &mut meta,
                    &outcome,
                    &mut archive,
                    at_ms,
                )?;
                if !outcome.sync_fallback_era_ranges.is_empty() {
                    let archive_cap = ((request.b_hist_tokens as f64)
                        * (request.policy.archive_budget_ratio as f64))
                        as u32;
                    evict_excess_eras(
                        &mut meta,
                        archive_cap,
                        0,
                        &mut |meta| archive.breakdown(meta),
                        &mut |era_id| archive.era_end(era_id),
                    );
                }
                reclaim_cold_horizon_span_blobs(database, transaction, &request.owner, &mut meta)?;
                store_meta(database, transaction, &request.owner, &meta, at_ms)?;
                Ok(json!({
                    "episode_id": episode_id,
                    "sealed_seq": meta.latest_sealed_seq,
                    "projected_sealed_seq": meta.projected_sealed_seq,
                    "latest_episode_id": meta.latest_episode_id,
                    "origin": match episode.origin {
                        ArchiveOrigin::AsyncModelSummary => "async_model_summary",
                        ArchiveOrigin::DeterministicFallback => "deterministic_fallback",
                    },
                    "soft_seal_ticket": outcome.soft_seal_ticket,
                    "era_rollup_ticket": outcome.era_rollup_ticket,
                }))
            }
            LedgerOp::SealEra(request) => {
                let at_ms = now_ms(request.created_at_ms);
                let mut meta = load_meta(database, transaction, &request.owner)?;
                if meta.latest_era_covered_ep != request.expected_prev_era_covered_ep {
                    return Err(stale_cas());
                }
                if request.covered_episode_range.0 != meta.latest_era_covered_ep.saturating_add(1) {
                    return Err(stale_cas());
                }
                if request.covered_episode_range.1 - request.covered_episode_range.0 + 1 > 64 {
                    return Err(invalid_input("covered_episode_range"));
                }
                let mut episodes = Vec::new();
                for episode_id in request.covered_episode_range.0..=request.covered_episode_range.1
                {
                    let Some(episode) =
                        read_episode(database, transaction, &request.owner, episode_id)?
                    else {
                        return Err(stale_cas());
                    };
                    if episode.covered_seq_range.1 > meta.latest_sealed_seq {
                        return Err(stale_cas());
                    }
                    episodes.push(episode);
                }
                let covered_seq_range = (
                    episodes
                        .first()
                        .map(|episode| episode.covered_seq_range.0)
                        .unwrap_or(0),
                    episodes
                        .last()
                        .map(|episode| episode.covered_seq_range.1)
                        .unwrap_or(0),
                );
                let era_id = meta.latest_era_id.saturating_add(1);
                let era = if request.fallback_deterministic {
                    synthesize_deterministic_era(
                        era_id,
                        request.owner.frame_id,
                        request.covered_episode_range,
                        &episodes,
                    )
                } else {
                    era_from_payload(
                        request
                            .era_payload
                            .as_ref()
                            .ok_or_else(|| invalid_input("era_payload"))?,
                        era_id,
                        &request.owner,
                        request.covered_episode_range,
                        covered_seq_range,
                    )?
                };
                store_era(database, transaction, &request.owner, &era, at_ms)?;
                // Stage the completed async era in `latest_*` without mutating
                // `projected_era_*` or `evicted_era_upto` so live prompt
                // prefixes stay cache-hot until the next sweep or cold resume.
                meta.latest_era_id = era_id;
                meta.latest_era_covered_ep = request.covered_episode_range.1;
                let era_rollup_ticket = if meta
                    .latest_episode_id
                    .saturating_sub(meta.latest_era_covered_ep)
                    >= ERA_ROLLUP_BATCH_SIZE
                {
                    let start_ep = meta.latest_era_covered_ep + 1;
                    Some(EraRollupTicket {
                        expected_prev_era_covered_ep: meta.latest_era_covered_ep,
                        episode_range: (start_ep, start_ep + ERA_ROLLUP_BATCH_SIZE - 1),
                    })
                } else {
                    None
                };
                store_meta(database, transaction, &request.owner, &meta, at_ms)?;
                Ok(json!({
                    "era_id": era_id,
                    "covered_episode_end": meta.latest_era_covered_ep,
                    "projected_era_id_upto": meta.projected_era_id_upto,
                    "latest_era_id": meta.latest_era_id,
                    "era_rollup_ticket": era_rollup_ticket,
                }))
            }
            LedgerOp::MutateRuleBoard(request) => {
                let at_ms = now_ms(0);
                let mut rules = load_rules(
                    database,
                    transaction,
                    &request.owner.conversation_id,
                    request.owner.frame_id,
                )?;
                let changed =
                    rules.mutate(&request.key, request.value.clone(), request.updated_by_seq);
                if changed {
                    store_rules(
                        database,
                        transaction,
                        &request.owner.conversation_id,
                        request.owner.frame_id,
                        &rules,
                        at_ms,
                    )?;
                }
                Ok(json!({
                    "revision": rules.revision,
                    "key": request.key,
                    "changed": changed,
                    "active_value": request.value,
                }))
            }
            LedgerOp::RecallSpan(request) => {
                // Only the root frame may read a child frame; a sub-agent may
                // not walk sideways into a sibling or upward into the root.
                if let Some(caller) = request.caller_frame_id {
                    if caller != request.owner.frame_id && caller.0 != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "cross-frame ledger read refused",
                        ));
                    }
                }
                let meta = load_meta(database, transaction, &request.owner)?;
                let span_metas = read_span_metas_range(
                    database,
                    transaction,
                    &request.owner,
                    request.seq_start,
                    request.seq_end,
                )?;
                let mut spans = Vec::with_capacity(span_metas.len());
                let mut reclaimed_cold_horizon = false;
                if span_metas.is_empty() {
                    spans = read_spans_range(
                        database,
                        transaction,
                        &request.owner,
                        request.seq_start,
                        request.seq_end,
                    )?;
                } else {
                    for span_meta in &span_metas {
                        if let Some(full) =
                            read_span(database, transaction, &request.owner, span_meta.seq_no)?
                        {
                            spans.push(full);
                        } else if span_meta.seq_no <= meta.reclaimed_blob_seq_upto
                            && span_meta.l1_preview.is_some()
                        {
                            reclaimed_cold_horizon = true;
                            spans.push(span_meta.to_recalled_l1_span_record(&request.owner));
                        }
                    }
                }
                let page_text = render_recall_span_page(
                    &spans,
                    request.byte_offset,
                    request.keyword_filter.as_deref(),
                );
                Ok(json!({
                    "page_text": page_text,
                    "span_count": spans.len(),
                    "reclaimed_cold_horizon": reclaimed_cold_horizon,
                }))
            }
            LedgerOp::FoldFrame(request) => match &request.op {
                FoldOp::Enter {
                    parent_frame_id,
                    child_frame_id,
                } => {
                    let at_ms = now_ms(request.created_at_ms);
                    let parent_owner = LedgerOwner {
                        owner_user_id: request.owner.owner_user_id,
                        conversation_id: request.owner.conversation_id.clone(),
                        frame_id: *parent_frame_id,
                    };
                    let parent_rules = load_rules(
                        database,
                        transaction,
                        &parent_owner.conversation_id,
                        parent_owner.frame_id,
                    )?;
                    let child_id = match child_frame_id {
                        Some(child) if child.0 > 0 => *child,
                        _ => {
                            next_child_frame(database, transaction, &parent_owner.conversation_id)?
                        }
                    };
                    let child_owner = LedgerOwner {
                        owner_user_id: parent_owner.owner_user_id,
                        conversation_id: parent_owner.conversation_id.clone(),
                        frame_id: child_id,
                    };
                    let mut child_meta = load_meta(database, transaction, &child_owner)?;
                    if child_meta.parent_frame.is_some()
                        && child_meta.parent_frame != Some(*parent_frame_id)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "frame already belongs to another parent",
                        ));
                    }
                    if child_meta.parent_frame == Some(*parent_frame_id)
                        && load_head(database, transaction, &child_owner)?.next_seq > 1
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "frame already has records",
                        ));
                    }
                    child_meta.parent_frame = Some(*parent_frame_id);
                    child_meta.anchored_rule_revision = parent_rules.revision;
                    child_meta.anchored_rules_snapshot = parent_rules.active_snapshot();
                    store_meta(database, transaction, &child_owner, &child_meta, at_ms)?;
                    store_rules(
                        database,
                        transaction,
                        &child_owner.conversation_id,
                        child_owner.frame_id,
                        &parent_rules,
                        at_ms,
                    )?;
                    Ok(json!({
                        "op": "enter",
                        "frame_id": child_id.0,
                        "parent_frame_id": parent_frame_id.0,
                        "rule_revision": parent_rules.revision,
                    }))
                }
                FoldOp::Fold {
                    child_frame_id,
                    receipt_text,
                } => {
                    if has_subframe_receipt(database, transaction, &request.owner, *child_frame_id)?
                    {
                        return Ok(json!({
                            "op": "fold",
                            "child_frame_id": child_frame_id.0,
                            "duplicate": true,
                        }));
                    }
                    let child_owner = LedgerOwner {
                        owner_user_id: request.owner.owner_user_id,
                        conversation_id: request.owner.conversation_id.clone(),
                        frame_id: *child_frame_id,
                    };
                    let child_meta = load_meta(database, transaction, &child_owner)?;
                    let text = receipt_text.clone().unwrap_or_else(|| {
                        format!(
                            "sub-agent frame {} finished: seq 1..={}, episodes 1..={}, eras 1..={}",
                            child_frame_id.0,
                            child_meta.latest_sealed_seq,
                            child_meta.latest_episode_id,
                            child_meta.latest_era_id
                        )
                    });
                    let span = IncomingSpan {
                        role: SpanRole::SubFrameReceipt {
                            child_frame: *child_frame_id,
                        },
                        content_text: utf8_prefix_by_bytes(&text, 1600).to_owned(),
                        images: Vec::new(),
                        videos: Vec::new(),
                        reasoning_blocks: Vec::new(),
                        tool_calls: Vec::new(),
                        tool_arguments_json: None,
                        l0_recalled_attachment: None,
                    };
                    let outcome = append_spans(
                        database,
                        transaction,
                        &request.owner,
                        None,
                        &[span],
                        AppendSettings {
                            created_at_ms: request.created_at_ms,
                            b_hist_tokens: request.b_hist_tokens,
                            policy: request.policy,
                        },
                    )?;
                    Ok(json!({
                        "op": "fold",
                        "child_frame_id": child_frame_id.0,
                        "receipt": outcome,
                    }))
                }
                FoldOp::SettleColdResume => {
                    let at_ms = now_ms(request.created_at_ms);
                    let mut meta = load_meta(database, transaction, &request.owner)?;
                    migrate_working_facts_into_rules(database, transaction, &request.owner, at_ms)?;
                    let rules = load_rules(
                        database,
                        transaction,
                        &request.owner.conversation_id,
                        request.owner.frame_id,
                    )?;
                    let groups = read_groups_after(
                        database,
                        transaction,
                        &request.owner,
                        meta.projected_sealed_seq,
                    )?;
                    let archive_cap = ((request.b_hist_tokens as f64)
                        * (request.policy.archive_budget_ratio as f64))
                        as u32;
                    let archive = load_archive_index(database, transaction, &request.owner, &meta)?;
                    settle_cold_resume_meta(
                        &mut meta,
                        &rules,
                        &groups,
                        archive_cap,
                        |meta| archive.breakdown(meta),
                        |era_id| archive.era_end(era_id),
                    );
                    reclaim_cold_horizon_span_blobs(
                        database,
                        transaction,
                        &request.owner,
                        &mut meta,
                    )?;
                    store_meta(database, transaction, &request.owner, &meta, at_ms)?;
                    Ok(json!({
                        "op": "settle_cold_resume",
                        "saved_l0_start_group": meta.saved_l0_start_group.0,
                        "projected_sealed_seq": meta.projected_sealed_seq,
                        "projected_era_id_upto": meta.projected_era_id_upto,
                        "pinned_tombstones": meta.pinned_tombstones.len(),
                    }))
                }
            },
        }
    }
}

fn reclaim_cold_horizon_span_blobs(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    meta: &mut FrameMeta,
) -> io::Result<u64> {
    if meta.evicted_seq_upto <= meta.reclaimed_blob_seq_upto {
        return Ok(0);
    }
    let start_seq = meta.reclaimed_blob_seq_upto.saturating_add(1);
    let end_seq = meta.evicted_seq_upto;
    let metas = read_span_metas_range(database, transaction, owner, start_seq, end_seq)?;
    let mut reclaimed = 0u64;
    for span_meta in &metas {
        if matches!(
            span_meta.role,
            SpanRole::ToolResult { .. } | SpanRole::Assistant
        ) && span_meta.l1_preview.is_some()
        {
            let logical = span_key(&owner.conversation_id, owner.frame_id, span_meta.seq_no)?;
            let key = record_entity(transaction, SPAN_NAMESPACE, &logical)?;
            database.entity_delete(transaction, key)?;
            reclaimed += 1;
        }
    }
    meta.reclaimed_blob_seq_upto = end_seq;
    Ok(reclaimed)
}

/// Rewind one ledger frame to the state of a fresh frame over the same
/// canonical Turn transcript.
///
/// The ledger is append-only while a Turn advances, but `regenerate` and
/// `checkpoint_resume` rewrite the canonical Turn projection. The host Turn
/// rewrite transaction calls this helper before it commits, so the replaced
/// input, the discarded reply and every row derived from them stop being
/// readable at exactly the same durable boundary as the rewrite. The next
/// ledger-bound Attempt then takes the existing empty-ledger backfill from
/// canonical Turns instead of replaying the pre-rewrite spans.
///
/// Span bodies, inline span metadata, `span_term` postings, episode and era
/// documents, and the sub-frame receipt index are retired by frame-prefix
/// range. The frame head/meta are overwritten with fresh defaults and the rule
/// board document is removed (absence is the fresh board and keeps a later
/// cold-resume legacy import eligible); a child frame keeps its `parent_frame`
/// link so a later fold still targets the same parent. Episode mirrors in the
/// compatibility archive are
/// deleted for the same reason. Child frames themselves are independent
/// transcripts and stay readable on their own frame id; only the parent's
/// receipt span and receipt index disappear.
///
/// Returns the number of compatibility archive mirrors removed.
pub(crate) fn reset_frame(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    committed_at_ms: u64,
) -> io::Result<u64> {
    let at_ms = now_ms(committed_at_ms);
    let prefix = frame_prefix(&owner.conversation_id, owner.frame_id)?;
    let frame_doc_key = frame_key(&owner.conversation_id, owner.frame_id)?;
    let has_frame_state = read_doc(database, transaction, HEAD_NAMESPACE, &frame_doc_key)?
        .is_some()
        || read_doc(database, transaction, META_NAMESPACE, &frame_doc_key)?.is_some()
        || read_doc(database, transaction, RULE_BOARD_NAMESPACE, &frame_doc_key)?.is_some();
    if !has_frame_state {
        // A Turn rewrite in a conversation that never bound the ledger must
        // not seed frame defaults: an empty `rule_board` would suppress the
        // one-time legacy working-facts import on a later cold resume.
        let (span_start, span_end) = record_prefix_range(transaction, SPAN_NAMESPACE, &prefix)?;
        if database
            .entity_scan(transaction, &span_start, &span_end, 1)?
            .is_empty()
        {
            return Ok(0);
        }
    }
    let meta = load_meta(database, transaction, owner)?;
    let latest_episode_id = meta.latest_episode_id;
    let parent_frame = meta.parent_frame;
    for namespace in [
        SPAN_NAMESPACE,
        SPAN_META_NAMESPACE,
        SPAN_TERM_NAMESPACE,
        EPISODE_NAMESPACE,
        ERA_NAMESPACE,
        EPISODE_TERM_NAMESPACE,
        SUBFRAME_RECEIPT_NAMESPACE,
    ] {
        let (start, end) = record_prefix_range(transaction, namespace, &prefix)?;
        database.entity_retire_range(transaction, &start, &end)?;
    }
    store_head(database, transaction, owner, &FrameHead::default(), at_ms)?;
    store_meta(
        database,
        transaction,
        owner,
        &FrameMeta::new(owner.frame_id, parent_frame),
        at_ms,
    )?;
    // Remove the rule board instead of writing an empty document: absence is
    // the default board, and it keeps a later cold resume eligible for the
    // one-time legacy working-facts import that `store_rules` would suppress.
    database.entity_delete(
        transaction,
        record_entity(transaction, RULE_BOARD_NAMESPACE, &frame_doc_key)?,
    )?;
    let archive_ids: BTreeSet<String> = (1..=latest_episode_id)
        .map(|episode_id| {
            format!(
                "ledger-ep-{}",
                short_identity(&format!(
                    "{}:{}:{}",
                    owner.conversation_id, owner.frame_id.0, episode_id
                ))
            )
        })
        .collect();
    crate::compaction_archive::delete_ledger_mirrors(
        database,
        transaction,
        &owner.conversation_id,
        &archive_ids,
    )
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct LedgerSlimReport {
    pub frames_scanned: u64,
    pub blobs_reclaimed: u64,
    pub bytes_reclaimed: u64,
}

/// Offline / maintenance sweep for frames whose Cold Horizon (`evicted_seq_upto`)
/// already advanced before automatic blob reclamation shipped. Reclaims raw
/// `SPAN_NAMESPACE` blobs for `ToolResult` / `Assistant` spans with inline
/// `l1_preview` in `(reclaimed_blob_seq_upto + 1)..=evicted_seq_upto`.
pub(crate) fn slim_conversation_ledger(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    _tenant_id: u64,
    owner_user_id: u64,
    conversation_id: &str,
    committed_at_ms: u64,
    dry_run: bool,
) -> io::Result<LedgerSlimReport> {
    let prefix = conversation_tag(conversation_id)?;
    let (start, end) = record_prefix_range(transaction, META_NAMESPACE, &prefix)?;
    let mut report = LedgerSlimReport::default();
    for (logical, raw) in scan_docs(database, transaction, META_NAMESPACE, &start, &end, 4096)? {
        let Some(suffix) = logical.get(prefix.len()..) else {
            continue;
        };
        let Ok(frame_raw) = u64::from_str_radix(suffix, 16) else {
            continue;
        };
        let mut meta: FrameMeta = serde_json::from_value(raw)
            .map_err(|err| invalid_data(&format!("corrupt ledger frame meta: {err}")))?;
        report.frames_scanned += 1;
        if meta.evicted_seq_upto <= meta.reclaimed_blob_seq_upto {
            continue;
        }
        let owner = LedgerOwner {
            owner_user_id,
            conversation_id: conversation_id.to_owned(),
            frame_id: FrameId(frame_raw),
        };
        let start_seq = meta.reclaimed_blob_seq_upto.saturating_add(1);
        let end_seq = meta.evicted_seq_upto;
        let metas = read_span_metas_range(database, transaction, &owner, start_seq, end_seq)?;
        let mut frame_reclaimed = 0u64;
        for span_meta in &metas {
            if matches!(
                span_meta.role,
                SpanRole::ToolResult { .. } | SpanRole::Assistant
            ) && span_meta.l1_preview.is_some()
            {
                let span_logical =
                    span_key(&owner.conversation_id, owner.frame_id, span_meta.seq_no)?;
                let key = record_entity(transaction, SPAN_NAMESPACE, &span_logical)?;
                if let Some(existing) = database.entity_get(transaction, &key)? {
                    let logical_bytes = crate::versioned_document::stored_document_logical_bytes(
                        &existing,
                        SPAN_NAMESPACE,
                    )
                    .unwrap_or(span_meta.content_bytes as u64);
                    report.blobs_reclaimed += 1;
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(logical_bytes);
                    frame_reclaimed += 1;
                    if !dry_run {
                        database.entity_delete(transaction, key)?;
                    }
                }
            }
        }
        if !dry_run && (frame_reclaimed > 0 || meta.reclaimed_blob_seq_upto < end_seq) {
            meta.reclaimed_blob_seq_upto = end_seq;
            store_meta(database, transaction, &owner, &meta, committed_at_ms)?;
        }
    }
    Ok(report)
}

fn subframe_receipt_logical_key(owner: &LedgerOwner, child_frame: FrameId) -> io::Result<String> {
    Ok(format!(
        "{}{:016x}",
        frame_prefix(&owner.conversation_id, owner.frame_id)?,
        child_frame.0
    ))
}

fn record_subframe_receipt_index(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    child_frame: FrameId,
) -> io::Result<()> {
    let logical = subframe_receipt_logical_key(owner, child_frame)?;
    let key = record_entity(transaction, SUBFRAME_RECEIPT_NAMESPACE, &logical)?;
    database.entity_put(transaction, key, TERM_ROW_VALUE.to_vec())
}

/// A completed sub-frame folds into exactly one parent receipt. A repeated
/// different `command_id` therefore answers the existing receipt instead of
/// appending a duplicate, verified in O(1) via `SUBFRAME_RECEIPT_NAMESPACE`.
fn has_subframe_receipt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    child_frame: FrameId,
) -> io::Result<bool> {
    let logical = subframe_receipt_logical_key(owner, child_frame)?;
    let key = record_entity(transaction, SUBFRAME_RECEIPT_NAMESPACE, &logical)?;
    Ok(database.entity_get(transaction, &key)?.is_some())
}

fn next_child_frame(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<FrameId> {
    let prefix = conversation_tag(conversation_id)?;
    let (start, end) = record_prefix_range(transaction, META_NAMESPACE, &prefix)?;
    let mut highest = 0u64;
    for (logical, _) in scan_docs(database, transaction, META_NAMESPACE, &start, &end, 4096)? {
        if let Some(suffix) = logical.get(prefix.len()..) {
            if let Ok(frame) = u64::from_str_radix(suffix, 16) {
                highest = highest.max(frame);
            }
        }
    }
    Ok(FrameId(highest.saturating_add(1)))
}

#[cfg(test)]
#[path = "ledger_ops_tests.rs"]
mod tests;
