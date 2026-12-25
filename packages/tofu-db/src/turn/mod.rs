//! Canonical owner-scoped Turn authority and ordered transcript indexes.
//!
//! Turn documents may overflow to blobs, while small entity records keep lane
//! allocation, ordered reads, search invalidation, and sync replay atomic with
//! the conversation header and command receipt.

mod attempts;
mod compaction;
mod events_and_recovery;
mod keys_and_indexes;
mod mutations;
mod projection;
mod reads;

#[path = "agent_machine_tokens.generated.rs"]
mod agent_machine_tokens;
#[cfg(test)]
pub(crate) use tofu_compaction::context_ledger::context_compiler;
#[path = "../conversation_diagnostic.rs"]
pub(crate) mod diagnostic;
pub(crate) mod dispatchable_index;
#[path = "../turn_effect_interruption.rs"]
mod effect_interruption;
pub(crate) mod event_retirement;
pub(crate) mod execution_frame;
#[cfg(test)]
pub(crate) use tofu_compaction::context_ledger::l1_skeleton;
pub(crate) mod ledger_ops;
mod metadata_read;
mod metadata_summary;
pub(crate) mod model_context;
pub(crate) mod project_birth;
pub(crate) mod projection_page;
pub(crate) mod projection_residency;
pub(crate) mod projection_slim;
#[cfg(test)]
pub(crate) use tofu_compaction::context_ledger::reconcile_watermarks;
mod recovery_index;
mod snapshot_phase;
pub(crate) use tofu_compaction::context_ledger::span_ledger;
mod sync_attempt_reference;
mod text_tail;
pub(crate) mod usage_projection;

use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::conversation_header::TurnDefaults;
use crate::conversation_header::TENANT_GLOBAL_OWNER_ID;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::ATTEMPT_DISPATCHABLE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_TURN_COUNT_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_TURN_DIRECTORY_NAMESPACE;
use crate::generated_tofudb_ir::MAX_ATTEMPTS_PER_TURN;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_PRUNE_ATTEMPTS_PER_TRANSACTION;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_PRUNE_MATERIALIZED_BYTES;
use crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_TIMING_TRACE_PERSISTED_BYTES;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_HEAD_PATCHES;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_PATCH_BYTES;
use crate::generated_tofudb_ir::TURN_ACTIVITY_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_COMPACTION_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_LIVE_ATTEMPT_NAMESPACE;
use crate::generated_tofudb_ir::TURN_METADATA_SUMMARY_NAMESPACE;
use crate::generated_tofudb_ir::TURN_PROJECTION_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::TURN_TOMBSTONE_NAMESPACE;
use serde::Serialize;
use serde_json::json;
use serde_json::value::RawValue;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::io;

#[cfg(test)]
use crate::generated_tofudb_ir::ATTEMPT_EVENT_SYNC_REFERENCE_NAMESPACE;
#[cfg(test)]
use crate::generated_tofudb_ir::ATTEMPT_ID_CLAIM_NAMESPACE;
#[cfg(test)]
use crate::generated_tofudb_ir::CONVERSATION_SYNC_AGE_INDEX_NAMESPACE;
#[cfg(test)]
use crate::generated_tofudb_ir::CONVERSATION_SYNC_EVENT_NAMESPACE;
#[cfg(test)]
use crate::generated_tofudb_ir::GENERATION_ATTEMPT_NAMESPACE;
#[cfg(test)]
use crate::generated_tofudb_ir::MAX_ATTEMPT_TOMBSTONE_BYTES;
#[cfg(test)]
use crate::generated_tofudb_ir::MAX_ATTEMPT_TURN_DIRECTORY_BYTES;
#[cfg(test)]
use crate::generated_tofudb_ir::MAX_TIMING_TRACE_CLIENT_OBSERVATIONS;
#[cfg(test)]
use crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE;
#[cfg(test)]
use crate::generated_tofudb_ir::TURN_SEARCH_DIRTY_NAMESPACE;
#[cfg(test)]
use crate::generated_tofudb_ir::TURN_TOMBSTONE_AGE_INDEX_NAMESPACE;

#[cfg(test)]
pub(crate) use attempts::attempt_start;
#[cfg(test)]
use attempts::{
    append_perception_observation, compact_timing_trace, store_attempt_document, TRACE_MAX_SPANS,
    TRACE_MAX_STATUS_ENTRIES,
};
pub(crate) use attempts::{
    attempt_bind, attempt_claim, attempt_create, attempt_dispatch_worker,
    attempt_dispatchable_list, attempt_exists_for_task_in_conversation, attempt_get,
    attempt_get_by_command_with_config, attempt_get_with_config, attempt_has_entered,
    attempt_start_with_automation, current_attempt_bound_to_task, current_main_attempt_config,
    desktop_wait_attempt_config, live_turn_projection_revision, perception_observation_is_valid,
    perception_record, resume_plan_read, timing_trace_get, timing_trace_list,
};
use attempts::{
    attempt_later_turns, attempt_resume_anchor, attempt_resume_projection, attempt_source,
    load_attempt_for_update,
};
pub(crate) use events_and_recovery::{
    cleanup, event_record, event_record_adjacent, events_list, events_prune, recover, sync_prune,
};
use events_and_recovery::{
    delete_attempt_event_rows, max_receipt_write_bytes, restart_settlement,
    restart_settlement_before_unproduced_resume,
};
#[cfg(test)]
use events_and_recovery::{
    event_projection_evidence_bytes, event_record_mode, load_event_record_state,
    publish_event_record, store_event_projection, terminal_continuation_candidate,
    validate_settleable_turn_size, EventPublication,
};
#[cfg(test)]
use keys_and_indexes::{
    activity_index_key, append_attempt_turn_directory, append_settled_response_bytes,
    attempt_sync_reference_prefix, attempt_turn_count_key, conversation_sync_event,
    decode_attempt_locator, decode_attempt_turn_directory, decode_lane_state, decode_turn_value,
    decode_updated_index_value, encode_activity_index_value, encode_lane_state,
    encode_response_raw, encode_tombstone_attempt_ids, encode_updated_index_value,
    global_identity_claim_key, legacy_attempt_key, next_sync_sequence, put_attempt_timing_indexes,
    put_lane_compaction_index, recovery_index_value, serialize_document_with_raw_projection,
    settled_turn_upsert_event_bytes, store_attempt_turn_directory, store_changed_lane_turn,
    store_sync_event_bytes, sync_age_index_value, terminal_attempt_settled_at,
    tombstone_age_index_key, tombstone_index_key, updated_index_key, AttemptLocator,
    CreatePairResponse, QueueResumeResponse, TurnUpsertPayload, TurnUpsertSyncEvent,
    MAX_DELTA_ROWS, MAX_TOMBSTONE_PRUNE_ROWS, TOMBSTONE_RETENTION_MS,
};
pub(crate) use keys_and_indexes::{
    after_key, attempt_event_head_key, attempt_event_key, attempt_event_prefix, attempts_all_live,
    conversation_executable_ranges, conversation_identity_records, conversation_recoverable_ranges,
    conversation_turn_count, has_owned_document_attachment, lane_has_live_attempt,
    model_context_revision, read_lane_state, release_conversation_identity_claims,
    store_queue_injection_ack_sync_event, swarm_read_attempt_document, swarm_read_turn_document,
    ConversationIdentityRecord, MAX_RELATED_TURNS_PER_ANNOUNCEMENT, MAX_VISIBLE_PHASE_INDEX,
    MAX_VISIBLE_TURNS_PER_SYNCHRONIZATION,
};
#[cfg(test)]
pub(crate) use keys_and_indexes::{
    append_attempt_event, attempt_event_retention_index_key, encode_attempt_locator,
    main_turn_count, reference_attempt_events_for_test, remove_attempt_command_for_test,
    without_sync_lineage, AttemptEventAppend, LaneState,
};
use keys_and_indexes::{
    attempt_is_live, attempt_key, attempt_sync_reference_key, conflict, conversation_prefix,
    conversation_sync_event_key, decode_activity_index_value, decode_tombstone_attempt_ids,
    decode_tombstone_turn_id, decode_u64, dispatchable_index_key, dispatchable_index_value,
    effective_activity_timestamp, entity_key, invalid_data, invalid_input,
    lane_compaction_index_key, lane_count_key, lane_count_of, lane_index_key,
    lane_live_attempt_prefix, lane_prefix, load_attempt_identity_ids, load_attempt_turn_directory,
    put_legacy_recovery_index, recovery_index_key, turn_key, turn_logical_key,
    ATTEMPT_EVENT_DOCUMENT_IDENTITY, DOCUMENT_IDENTITY, INDEX_PAGE_ROWS, MAX_LIST_ROWS,
    MAX_SCAN_PAGES, PROJECTION_HEAD_DOCUMENT_IDENTITY, SYNC_DOCUMENT_IDENTITY,
};
#[cfg(test)]
pub(crate) use mutations::append_settled;
use mutations::preserve_guidance_answers;
pub(crate) use mutations::{
    answer_guidance, append_settled_with_config, append_settled_with_receipt_proof, branch_create,
    branch_delete, clone_conversation_turns, compact, create_pair, delete, queue_activate,
    queue_cancel, related_announce, stable_clone_identity, steer_commit, update_projection,
    valid_attended_input_edit, valid_resume_input_update, visible_sync, SettledAppendResponse,
};
#[cfg(test)]
use mutations::{
    prune_expired_tombstones, visible_attempt_identity, visible_settlement, visible_turn_identity,
};
#[cfg(test)]
use projection::strip_agent_machine_tokens;
#[cfg(test)]
pub(crate) use projection::HEAD_MATERIALIZATIONS;
use projection::{
    encode_response, materialize_projection_head, materialize_turn, projection_checkpoint_key,
    projection_head_from_document, projection_head_id, projection_head_prefix,
    projection_patch_key, public_turn, store_projection_checkpoint, store_projection_head_patch,
    LoadedTurnForAttempt, ProjectionHeadDescriptor,
};
pub(crate) use projection::{
    fold_projection_initiator, visible_tool_segment, AdjacentEventProjection,
};
#[cfg(test)]
use projection::{
    normalize_visible_origin, projection_head_range, projection_head_value,
    retire_event_projection_head, retire_updated_projection_head, terminalize_restored_projection,
    visible_shape,
};
use reads::get_public_value;
pub(crate) use reads::{
    activity_intervals, exists, get, get_with_projection, image_get, legacy_messages, list,
    list_delta, main_lane_sequence, materialize_lane_range_with_max_ordinal, revision,
    search_projection_revisions, search_projection_turn, sync_change_page, sync_page,
    sync_round_directory, sync_snapshot_with_proof, SearchSourceTurn,
};
#[cfg(test)]
use reads::{
    legacy_message, legacy_messages_full, legacy_role, python_truthy, sync_head,
    SyncSnapshotResponse,
};
#[cfg(test)]
pub(crate) use reads::{list_values_until, materialize_lane_range};
#[cfg(test)]
pub(crate) use reads::{sync_changes, sync_snapshot};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TurnConflictKind {
    InProgress,
    LaneAdvanced,
    ParentInvalid,
    ProjectionStale,
    SupersededByHuman,
    LaterTurnsUnacknowledged,
    LaterTurnsChanged,
}

impl fmt::Display for TurnConflictKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InProgress => "turn is in progress",
            Self::LaneAdvanced => "turn lane advanced",
            Self::ParentInvalid => "turn parent is invalid",
            Self::ProjectionStale => "turn projection revision is stale",
            Self::SupersededByHuman => "turn superseded by human",
            Self::LaterTurnsUnacknowledged => "later turns would be discarded unacknowledged",
            Self::LaterTurnsChanged => "acknowledged later turns changed",
        })
    }
}

impl std::error::Error for TurnConflictKind {}

fn typed_conflict(kind: TurnConflictKind) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, kind)
}

pub(crate) fn conflict_kind(error: &io::Error) -> Option<TurnConflictKind> {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<TurnConflictKind>())
        .copied()
}

/// Public presentation identity of one stored Turn, with the same `turnId`
/// fallback used by public Turn producers for legacy rows.
pub(crate) fn turn_presentation_id(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<Option<String>> {
    let Some(value) = metadata_read::get_value(database, transaction, conversation_id, turn_id)?
    else {
        return Ok(None);
    };
    Ok(value
        .get("presentationId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            value
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }))
}

pub(crate) struct AppendSettledRequest {
    pub conversation_id: String,
    pub actor: String,
    pub status: String,
    pub projection_json: Vec<u8>,
    /// Pre-extracted `projection.timestamp` from the compiler's raw-map
    /// pass; keeps the hot path free of a full typed projection parse.
    pub projection_timestamp: Option<Value>,
    pub settlement_json: Vec<u8>,
    pub lane_id: String,
    pub command_id: String,
    pub kind: String,
    pub run_id: String,
    pub turn_id: String,
    pub attempt_id: Option<String>,
    pub created_at_ms: u64,
    pub committed_at_ms: u64,
    pub defaults: TurnDefaults,
}

#[derive(Clone, Debug)]
pub struct CreatePairQueueBinding {
    pub queue_id: String,
    pub message: Map<String, Value>,
    pub kind: String,
    pub priority: u64,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct CreatePairRequest {
    pub automation_agent: Option<tofu_contracts::automation_agent::QueueClaim>,
    pub(crate) require_new_conversation: bool,
    pub dispatch_worker: bool,
    pub dispatch_principal: Option<(Value, String)>,
    pub(crate) project_birth: Option<project_birth::Request>,
    pub conversation_id: String,
    pub command_id: String,
    pub dispatch_mode: String,
    pub lane_id: String,
    pub input_actor: String,
    pub output_actor: String,
    pub input_projection: Map<String, Value>,
    pub input_presentation_id: String,
    pub output_presentation_id: String,
    pub input_kind: String,
    pub output_kind: String,
    pub run_id: String,
    pub config: Map<String, Value>,
    pub parent_turn_id: Option<String>,
    pub require_lane_idle: bool,
    pub require_parent_is_lane_tail: bool,
    pub expected_parent_projection_revision: Option<u64>,
    pub expected_conversation_revision: Option<u64>,
    pub require_parent_not_stopped: bool,
    pub reject_if_human_queued: bool,
    pub input_turn_id: String,
    pub output_turn_id: String,
    pub input_attempt_id: Option<String>,
    pub output_attempt_id: String,
    pub queue_binding: Option<CreatePairQueueBinding>,
    pub created_at_ms: u64,
    pub committed_at_ms: u64,
    pub defaults: TurnDefaults,
}

#[derive(Clone, Debug)]
pub struct QueueTransitionRequest {
    pub conversation_id: String,
    pub queue_id: String,
    pub committed_at_ms: u64,
    pub expected_row_instance_id: Option<String>,
    pub expected_attempt_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SteerCommitRequest {
    pub conversation_id: String,
    pub attempt_id: String,
    pub command_id: String,
    pub text: String,
    /// The steered input's display images (`steer_preview_images`), stored on
    /// the record's preview exactly as the SQL authority stores them.
    pub images: Vec<Value>,
    /// The steered input's author record (`TurnSteerAuthor`), stored once with
    /// the record it belongs to; a replayed steer keeps the original.
    pub author: Option<Value>,
    /// Server-authored receipt for a long nonhuman Router notice.
    pub router_report_notice: Option<tofu_contracts::router_report_notice::SteerWitness>,
    pub updated_at_ms: u64,
    pub committed_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct RelatedAnnounceRequest {
    pub attempt_id: String,
    pub turn_ids: Vec<String>,
    pub updated_at_ms: u64,
    pub committed_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct VisibleSyncRequest {
    pub worker_claim: Option<crate::worker_job::PublicationClaim>,
    pub conversation_id: String,
    pub attempt_id: String,
    pub root_turn_id: String,
    pub messages: Vec<Map<String, Value>>,
    pub default_kind: String,
    pub run_id: String,
    pub live: bool,
    pub start_index: u64,
    pub updated_at_ms: u64,
    pub committed_at_ms: u64,
}

pub(crate) struct ProjectionUpdateRequest {
    pub preserve_activity: bool,
    pub conversation_id: String,
    pub turn_id: String,
    pub projection_json: Vec<u8>,
    pub expected_projection_revision: u64,
    pub updated_at_ms: u64,
    pub committed_at_ms: u64,
}

pub(crate) struct BranchCreateRequest {
    pub conversation_id: String,
    pub parent_turn_id: String,
    pub lane_id: String,
    pub title: String,
    pub kind: String,
    pub anchor_text: String,
    pub parent_selection: String,
    pub expected_projection_revision: u64,
    pub updated_at_ms: u64,
    pub committed_at_ms: u64,
}

pub(crate) struct BranchDeleteRequest {
    pub conversation_id: String,
    pub parent_turn_id: String,
    pub lane_id: String,
    pub deleted_at_ms: u64,
    pub committed_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct AttendedAttemptDispatch {
    pub principal: Value,
    pub tenant_label: String,
    pub conversation_revision: u64,
    pub reviewed_conversation_revision: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct AttemptCreateRequest {
    pub attended_dispatch: Option<AttendedAttemptDispatch>,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub command_id: String,
    pub operation: String,
    pub dispatch_mode: String,
    pub expected_projection_revision: u64,
    pub resume_anchor: Option<Map<String, Value>>,
    pub config: Value,
    pub input_update: Option<Map<String, Value>>,
    pub expected_input_projection_revision: Option<u64>,
    pub target_actor: Option<String>,
    pub target_kind: Option<String>,
    /// Exact later-Turn ids the caller acknowledged discarding. `None`
    /// refuses every non-empty deletion closure.
    pub discard_later_turn_ids: Option<BTreeSet<String>>,
    pub created_at_ms: u64,
    pub committed_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct AttemptDispatchWorkerRequest {
    pub attempt_id: String,
    pub automation_agent: Option<tofu_contracts::automation_agent::QueueClaim>,
    pub project_assignment: Option<String>,
    pub cancel_staged_project_assignment: bool,
    pub project_scope_change_id: Option<String>,
    pub user_id: u64,
    pub principal: Value,
    pub tenant_label: String,
    pub priority: u16,
    pub now_ms: u64,
}

#[derive(Clone, Debug)]
pub struct RecoverRequest {
    pub max_rows: usize,
    pub max_bytes: usize,
    pub created_before_ms: Option<u64>,
    pub exclude_task_ids: BTreeSet<String>,
    pub now_ms: u64,
}

#[derive(Clone, Debug)]
pub struct EventPruneRequest {
    pub settled_before_ms: u64,
    pub max_attempts: usize,
    pub max_rows: usize,
}

#[derive(Clone, Debug)]
pub struct SyncPruneRequest {
    pub created_before_ms: u64,
    pub max_rows: usize,
}

#[derive(Clone, Debug)]
pub struct CleanupRequest {
    pub retention_ms: u64,
    pub limit: usize,
    pub now_ms: u64,
}

#[derive(Clone, Debug)]
pub struct CompactProjectionUpdate {
    pub turn_id: String,
    pub expected_projection_revision: u64,
    pub projection_json: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct CompactRequest {
    pub conversation_id: String,
    pub expected_conversation_revision: u64,
    pub summary_turn_id: String,
    pub summary_projection_json: Vec<u8>,
    pub manual_archive_json: Option<Vec<u8>>,
    pub delete_turn_ids: Vec<String>,
    pub projection_updates: Vec<CompactProjectionUpdate>,
    pub insert_after_turn_id: Option<String>,
    pub insert_before_turn_id: Option<String>,
    pub now_ms: u64,
}

#[derive(Clone, Debug)]
pub struct PerceptionRecordRequest {
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub observation: Map<String, Value>,
    pub recorded_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct EventRecordRequest {
    pub worker_claim: Option<crate::worker_job::PublicationClaim>,
    pub steer_delivery: Option<tofu_contracts::turn_steer::Delivery>,
    pub model_continuation: Value,
    pub attempt_id: String,
    pub task_id: String,
    pub terminal: bool,
    pub status: String,
    pub slim: bool,
    pub content: String,
    pub thinking: String,
    pub projection: Value,
    pub projection_patch: Option<Map<String, Value>>,
    pub projection_segments_stable: bool,
    pub settlement: Map<String, Value>,
    pub error: Map<String, Value>,
    pub event_type: String,
    pub event_payload: Map<String, Value>,
    pub background_command_ack: Option<Value>,
    pub task_event: Option<crate::transaction_ir::IndexedStreamAppendItem>,
    pub preceding_task_events: Vec<crate::transaction_ir::IndexedStreamAppendItem>,
    pub flow_root_attempt_id: String,
    pub now_ms: u64,
}

#[cfg(test)]
mod context_ledger_tests;

#[cfg(test)]
mod tests {
    include!("../turn_tests.rs");
}

#[cfg(test)]
mod append_settled_hotpath_tests {
    include!("../turn_append_settled_hotpath_tests.rs");
}

#[cfg(test)]
mod projection_retirement_tests {
    include!("../turn_projection_retirement_tests.rs");
}

#[cfg(test)]
mod metadata_read_tests;

#[cfg(test)]
mod event_prune_tests;

#[cfg(test)]
mod attempt_event_bound_tests;

#[cfg(test)]
mod sync_prune_tests;

#[cfg(test)]
#[path = "../turn_event_load_tests.rs"]
mod event_load_tests;

#[cfg(test)]
#[path = "../turn_projection_reuse_specs.rs"]
mod reuse_specs;

#[cfg(test)]
#[path = "../turn_projection_residency_tests.rs"]
mod residency_tests;

#[cfg(test)]
#[path = "../turn_sync_changes_bytes_tests.rs"]
mod sync_changes_bytes_tests;

#[cfg(test)]
#[path = "../turn_sync_lineage_tests.rs"]
mod sync_lineage_tests;

#[cfg(test)]
mod lane_state_tests {
    use super::*;

    fn key_head(v: u64) -> Vec<u8> {
        v.to_le_bytes().to_vec()
    }

    #[test]
    fn lane_state_codec_round_trips_and_reads_legacy_rows() {
        let legacy = key_head(41);
        let state = decode_lane_state(&legacy, "legacy").unwrap();
        assert_eq!(
            state,
            LaneState {
                head: 41,
                count: None,
                last_turn_id: None
            }
        );

        let fused = LaneState {
            head: 7,
            count: Some(3),
            last_turn_id: Some("turn-xyz".to_owned()),
        };
        let encoded = encode_lane_state(&fused);
        assert_eq!(decode_lane_state(&encoded, "fused").unwrap(), fused);

        let empty_tail = LaneState {
            head: 0,
            count: Some(0),
            last_turn_id: None,
        };
        assert_eq!(
            decode_lane_state(&encode_lane_state(&empty_tail), "empty").unwrap(),
            empty_tail
        );
        // Garbage is rejected, never coerced.
        assert_eq!(
            decode_lane_state(b"\xff\x00", "bad").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            decode_lane_state(&encoded[..encoded.len() - 1], "truncated")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[cfg(test)]
#[path = "../turn_visible_settlement_tests.rs"]
mod visible_settlement_tests;

#[cfg(test)]
#[path = "../turn_search_revision_tests.rs"]
mod search_projection_revision_tests;

#[cfg(test)]
mod byte_window_tests {
    include!("../turn_byte_window_tests.rs");
}
