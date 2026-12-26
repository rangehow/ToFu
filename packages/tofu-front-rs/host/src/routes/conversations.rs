//! Native Rust handlers for API v4 conversation, compaction, queue & turn routes:
//! - `GET` / `HEAD` `/api/v4/conversations` (mirrors `packages/tofu-front-rs/host/src/routes/conversations.rs`)
//! - `GET` / `HEAD` `/api/v4/conversations/search` (mirrors `packages/tofu-front-rs/host/src/routes`)
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}` (mirrors `packages/tofu-front-rs/host/src/routes/conversations.rs`)
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/preview`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/export` (Markdown transcript or bounded text reference)
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/sync` (owned settled and active snapshots, including the browser reference view)
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/messages/by-id/{msgId}/activity`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/compactions`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/compactions/{archiveId}`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/rounds`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/history`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/{turnId}`
//! - `PATCH` `/api/v4/conversations/{conversationId}/turns/{turnId}`
//! - `POST` `/api/v4/conversations/{conversationId}/turns/settled`
//! - `POST` `/api/v4/conversations/{conversationId}/turns/{turnId}/perception`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/{turnId}/tool-results/{roundIndex}`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/{turnId}/images/{imageIndex}`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/{turnId}/tool-effects/{operationId}`
//! - `GET` / `HEAD` `/api/v4/chat/queue/{conversationId}`
//! - `GET` / `HEAD` `/api/v4/chat/autopilot/report`
//! - `POST` `/api/v4/chat/autopilot/arm` & `POST` `/api/v4/chat/autopilot/disarm` (idle fast-path native; active falls through)
//! - `GET` / `HEAD` `/api/v4/chat/flow-trace/{taskId}` (persisted/idle native; active falls through)
//! - `PATCH` `/api/v4/chat/tool-state/{conversationId}`
//! - `POST` `/api/v4/conversations/branches/classify`
//! - `POST` `/api/v4/conversations/config/resolve`
//! - `POST` `/api/v4/conversations/settings/resolve`
//! - `PATCH` `/api/v4/conversations/{conversationId}/settings/resolve`
//! - `PATCH` `/api/v4/conversations/{conversationId}/title`
//! - `PATCH` `/api/v4/conversations/{conversationId}/settings`
//! - `DELETE` `/api/v4/conversations/{conversationId}` (falls through to Python
//!   if an active durable worker job is running for the conversation)
//! - `POST` `/api/v4/conversations/{conversationId}/restore`
//! - `POST` `/api/v4/conversations/{conversationId}/clone`
//! - `POST` `/api/v4/conversations/{conversationId}/turns/delete`
//! - `POST` `/api/v4/conversations/{conversationId}/turns/{turnId}/lanes`
//! - `DELETE` `/api/v4/conversations/{conversationId}/turns/{turnId}/lanes/{laneId}`
//! - `DELETE` `/api/v4/conversations/{conversationId}/queue/{queueId}`
//! - `DELETE` `/api/v4/conversations/{conversationId}/compact/scheduled/{requestId}`
//! - `DELETE` `/api/v4/chat/queue/{conversationId}` (falls through if any row
//!   carries a live `attemptId`)
//! - `DELETE` `/api/v4/chat/queue/{conversationId}/{queueId}` (falls through if
//!   the target row carries a live `attemptId`)

use crate::auth::AuthContext;
use crate::conversation_sse::{decode_cursor, encode_cursor, is_lineage_value, ReplayPosition};
mod snapshot_projection;
use crate::routes::{
    encode_v4_envelope_bytes, http_idempotency_command_id, if_none_match_matches, is_strict_int,
    json_bytes_gzip_response, json_bytes_response, native_error_response,
    native_storage_error_response, now_millis, optional_bool, optional_str, parse_json_body,
    percent_decode_segment, random_hex, require_owner_id, sorted_json_sha256_hex, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_forbidden, v4_json_response, v4_not_found,
    v4_problem, v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, ETAG};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

mod chat_control;
mod export_markdown;
mod helpers;
mod history_page;
mod lifecycle_mutations;
mod queue_and_branches;
mod read_list;
mod reference_export;
mod session_clear;
mod settings_resolution;
pub(crate) mod supervision;
mod sync_projection;
mod turn_artifacts;
mod turn_mutations;
mod usage_recovery_preview;

use chat_control::{
    handle_autopilot_arm, handle_autopilot_disarm, handle_autopilot_kick, handle_chat_abort,
    handle_chat_background_command, handle_chat_flow_trace, handle_chat_human_response,
    handle_chat_interrupt_command, handle_chat_stdin_response, handle_compact_conversation,
    handle_usage_recovery_get_v3, handle_usage_recovery_post_v3,
};
use export_markdown::handle_export_conversation;
pub(crate) use helpers::decode_standard_base64;
use helpers::{
    const_time_eq, delete_receipt_command_id, is_lower_hex_of_len, json_val_truthy, server_boot_id,
    sha256_hex_bytes, sniff_image_mime, turn_image_owner_scope, value_to_py_str, COMMAND_TOOLS,
    CONTEXT_EXPERIMENT_BLOCKS, LAZY_READ_TOOLS, MAX_TURN_IMAGES, MAX_TURN_IMAGE_BYTES,
    MAX_TURN_IMAGE_ENCODED_CHARS, RESERVED_EXECUTION_FIELDS, SCHEDULED_COMPACTION_NAMESPACE,
    SEARCH_MAX_QUERY_CHARS, SEARCH_MAX_QUERY_TERMS, SEARCH_PAGE_RESULTS,
    SYNC_HEARTBEAT_INTERVAL_MS, UNSAFE_TOOL_FLAGS, UNSAFE_TOOL_STATUSES,
};
pub(super) use helpers::{native_turn_command_error, prepare_public_point_turn, raw_v3_ok};
use history_page::{
    adapt_turn_read, handle_turn_history_page, handle_turn_read, normalize_public_turn,
};
pub(super) use lifecycle_mutations::persist_title;
use lifecycle_mutations::{
    conversation_has_active_worker_job, handle_clone_conversation, handle_delete_conversation,
    handle_patch_settings, handle_rename_conversation, handle_restore_conversation,
};
pub(in crate::routes) use queue_and_branches::{
    classify_queue_source_kind, clear_pending_queue_items,
};
use queue_and_branches::{
    handle_autopilot_report, handle_cancel_scheduled_compaction, handle_chat_queue_clear,
    handle_chat_queue_get, handle_chat_queue_remove, handle_chat_tool_state,
    handle_classify_branch, handle_create_lane_v3, handle_delete_lane_v3, handle_delete_turns_v3,
    handle_queue_cancel_v3, scheduled_compaction_selector,
};
use read_list::{
    handle_conversation_preview, handle_get_compaction, handle_get_conversation,
    handle_list_compactions, handle_list_conversations, handle_message_activity,
    handle_search_conversations, handle_turn_round_directory, py_truthy_str,
};
#[cfg(test)]
use settings_resolution::resolve_conv_config_map;
use settings_resolution::{
    handle_patch_resolved_settings, handle_resolve_config, handle_resolve_settings,
};
pub(super) use settings_resolution::{
    normalize_model_ref, normalize_tool_profile, resolve_conv_settings_map,
};
use sync_projection::handle_sync_snapshot;
use turn_artifacts::{handle_turn_image, handle_turn_tool_effect, handle_turn_tool_result};
use turn_mutations::{
    handle_append_settled_turn_v3, handle_record_perception_v3, handle_update_turn_v3,
};

const CONVERSATION_SETTINGS_JSON: &str =
    include_str!("../../../../../contracts/conversation_settings_v1.json");

const MAX_LIST_LIMIT: i64 = 1_000;
const MAX_WINDOW: i64 = 500;
const SIDEBAR_DEFAULT_LIMIT: i64 = 500;
const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_TURN_HISTORY_PAGE: i64 = 256;
const WINDOW_BYTES_MIN: i64 = 65_536;
const WINDOW_BYTES_MAX: i64 = 16_777_216;
pub(super) const STREAMING_HEAD_READ_ATTEMPTS: usize = 4;
pub(super) const CONVERSATION_TASK_KIND: &str = "conversation-attempt";

const HEADER_X_TOTAL_COUNT: HeaderName = HeaderName::from_static("x-total-count");

const RESERVED_CONVERSATION_SINGLE_SEGMENTS: [&str; 5] = [
    "pending-resume",
    "search",
    "snapshot",
    "watches",
    "watch-events",
];

const SIDECAR_BLOCK_FIELDS: &[(&str, &str)] = &[
    ("origin", "origin"),
    ("contextSnapshot", "turn-context"),
    ("compaction", "compaction"),
    ("sessionBoundary", "session-boundary"),
    ("imageGeneration", "image-generation"),
    ("proposedPlan", "proposed-plan"),
    ("planExecution", "plan-execution"),
    ("activityTimeline", "activity-timeline"),
];

const ATTACHMENT_SIDECAR_FIELDS: &[&str] = &[
    "images",
    "attachments",
    "videos",
    "pdfTexts",
    "convRefs",
    "replyQuotes",
];

const INJECTION_LANE_FIELDS: &[(&str, &str)] = &[
    ("_inboxInjects", "inbox"),
    ("_peerInjects", "peer"),
    ("_userSteerInjects", "user-steer"),
    ("_bgCommandInjects", "bg-command"),
    ("_stallNudges", "stall-nudge"),
];

const LEGACY_LAST_ROUND_USAGE_FIELDS: [&str; 2] = ["subscriptionProvider", "accountId"];

struct SettingsVocabulary {
    catalog_keys: Vec<String>,
    catalog_set: BTreeSet<String>,
    private_keys: BTreeSet<String>,
}

fn settings_vocabulary() -> &'static SettingsVocabulary {
    static VOCAB: OnceLock<SettingsVocabulary> = OnceLock::new();
    VOCAB.get_or_init(|| {
        let document: Value = serde_json::from_str(CONVERSATION_SETTINGS_JSON)
            .expect("contracts/conversation_settings_v1.json is valid JSON");
        let keys = document
            .get("keys")
            .and_then(Value::as_object)
            .expect("conversation_settings_v1.json defines keys");
        let mut catalog_set = BTreeSet::new();
        for (key, spec) in keys {
            if spec.get("catalog").and_then(Value::as_bool) == Some(true) {
                catalog_set.insert(key.clone());
            }
        }
        let catalog_keys = catalog_set.iter().cloned().collect();
        let mut private_keys = tofu_storage_client::contract::contract()
            .private_conversation_setting_keys
            .clone();
        // Matches `packages/tofu-conversation-sync/src`.
        private_keys.insert("_portableImport".to_owned());
        private_keys.insert(session_clear::SESSION_BOUNDARY_SETTING_KEY.to_owned());
        SettingsVocabulary {
            catalog_keys,
            catalog_set,
            private_keys,
        }
    })
}

const TITLE_MAX_CHARS: usize = 60;
const PREVIEW_MAX_CHARS: usize = 280;
const COMPACTION_ARCHIVE_LIST_LIMIT: i64 = 200;
const DEVICE_WAIT_NAMESPACE: &str = "desktop.device_wait.v1";
const DEVICE_WAIT_PENDING_NAMESPACE: &str = "desktop.device_wait.pending.v1";

const MESSAGE_ACTIVITY_FIELDS: &[&str] = &[
    "segments",
    "toolRounds",
    "apiRounds",
    "_continueToolRounds",
    "_continueApiRounds",
    "toolSummary",
];

const QUEUE_PREVIEW_KEYS: &[&str] = &[
    "queueId",
    "position",
    "kind",
    "priority",
    "text",
    "sourceMessageId",
    "hasImages",
    "hasPdfs",
    "hasAttachments",
    "hasRefs",
    "hasQuotes",
    "timestamp",
    "isPeerMessage",
    "fromConv",
    "isPeerHuman",
    "inputTurnId",
    "outputTurnId",
    "attemptId",
    "steerFallback",
    "backgroundCommand",
    "leaseState",
    "sourceKind",
    "originConvId",
    "coalescedCount",
    "rowInstanceId",
    "drainPresentationId",
];

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    if method == Method::POST
        && matches!(
            path,
            "/api/v4/chat/autopilot/arm"
                | "/api/v4/chat/autopilot/disarm"
                | "/api/v4/chat/autopilot/kick"
                | "/api/v4/chat/stdin-response"
                | "/api/v4/chat/human-response"
        )
    {
        return true;
    }
    if method == Method::POST {
        for prefix in [
            "/api/v4/chat/abort/",
            "/api/v4/chat/interrupt-command/",
            "/api/v4/chat/background-command/",
        ] {
            if let Some(rest) = path.strip_prefix(prefix) {
                return !rest.is_empty()
                    && !rest.contains('/')
                    && percent_decode_segment(rest).is_some();
            }
        }
    }
    if path == "/api/v4/conversations" {
        return method == Method::POST;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/conversations/") {
        if rest.is_empty() {
            return false;
        }
        let parts: Vec<&str> = rest.split('/').collect();
        return match parts.as_slice() {
            ["watches"] => method == Method::POST,
            ["watches", raw_watch_id] => {
                method == Method::DELETE && percent_decode_segment(raw_watch_id).is_some()
            }
            [raw_id] => {
                method == Method::DELETE
                    && !RESERVED_CONVERSATION_SINGLE_SEGMENTS.contains(raw_id)
                    && percent_decode_segment(raw_id).is_some()
            }
            [raw_id, "title"] | [raw_id, "settings"] => {
                method == Method::PATCH && percent_decode_segment(raw_id).is_some()
            }
            [raw_id, "settings", "resolve"] => {
                method == Method::PATCH && percent_decode_segment(raw_id).is_some()
            }
            [raw_id, "restore"]
            | [raw_id, "clone"]
            | [raw_id, "compact"]
            | [raw_id, "clear-session"]
            | [raw_id, "intervene"] => {
                method == Method::POST && percent_decode_segment(raw_id).is_some()
            }
            ["branches", "classify"] | ["config", "resolve"] | ["settings", "resolve"] => {
                method == Method::POST
            }
            [raw_id, "turns", "delete"] | [raw_id, "turns", "settled"] => {
                method == Method::POST && percent_decode_segment(raw_id).is_some()
            }
            [raw_id, "turns", raw_turn] => {
                method == Method::PATCH
                    && percent_decode_segment(raw_id).is_some()
                    && percent_decode_segment(raw_turn).is_some()
            }
            [raw_id, "turns", raw_turn, "perception"]
            | [raw_id, "turns", raw_turn, "lanes"]
            | [raw_id, "turns", raw_turn, "usage-recovery"] => {
                method == Method::POST
                    && percent_decode_segment(raw_id).is_some()
                    && percent_decode_segment(raw_turn).is_some()
            }
            [raw_id, "turns", raw_turn, "lanes", raw_lane] => {
                method == Method::DELETE
                    && percent_decode_segment(raw_id).is_some()
                    && percent_decode_segment(raw_turn).is_some()
                    && percent_decode_segment(raw_lane).is_some()
            }
            [raw_id, "queue"] => {
                method == Method::DELETE && percent_decode_segment(raw_id).is_some()
            }
            [raw_id, "queue", raw_queue] => {
                method == Method::DELETE
                    && percent_decode_segment(raw_id).is_some()
                    && percent_decode_segment(raw_queue).is_some()
            }
            [raw_id, "compact", "scheduled", raw_req] => {
                method == Method::DELETE
                    && percent_decode_segment(raw_id).is_some()
                    && percent_decode_segment(raw_req).is_some()
            }
            _ => false,
        };
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/tool-state/") {
        return method == Method::PATCH
            && !rest.is_empty()
            && !rest.contains('/')
            && percent_decode_segment(rest).is_some();
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/queue/") {
        if rest.is_empty() || method != Method::DELETE {
            return false;
        }
        let parts: Vec<&str> = rest.split('/').collect();
        return match parts.as_slice() {
            [raw_conv_id] => percent_decode_segment(raw_conv_id).is_some(),
            [raw_conv_id, raw_queue_id] => {
                percent_decode_segment(raw_conv_id).is_some()
                    && percent_decode_segment(raw_queue_id).is_some()
            }
            _ => false,
        };
    }
    false
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/chat/autopilot/report" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        return Some(
            handle_autopilot_report(routes, method, path, query, headers, principal, request_id)
                .await,
        );
    }
    if path == "/api/v4/chat/autopilot/arm" {
        if method != Method::POST {
            return None;
        }
        return handle_autopilot_arm(routes, method, path, headers, body, principal, request_id)
            .await;
    }
    if path == "/api/v4/chat/autopilot/disarm" {
        if method != Method::POST {
            return None;
        }
        return handle_autopilot_disarm(routes, method, path, headers, body, principal, request_id)
            .await;
    }
    if path == "/api/v4/chat/autopilot/kick" {
        if method != Method::POST {
            return None;
        }
        return handle_autopilot_kick(routes, method, path, headers, body, principal, request_id)
            .await;
    }
    if path == "/api/v4/chat/stdin-response" {
        if method != Method::POST {
            return None;
        }
        return handle_chat_stdin_response(
            routes, method, path, headers, body, principal, request_id,
        )
        .await;
    }
    if path == "/api/v4/chat/human-response" {
        if method != Method::POST {
            return None;
        }
        return handle_chat_human_response(
            routes, method, path, headers, body, principal, request_id,
        )
        .await;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/abort/") {
        if !rest.is_empty() && !rest.contains('/') && method == Method::POST {
            let task_id = percent_decode_segment(rest)?;
            return handle_chat_abort(routes, &task_id, method, path, principal, request_id).await;
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/interrupt-command/") {
        if !rest.is_empty() && !rest.contains('/') && method == Method::POST {
            let task_id = percent_decode_segment(rest)?;
            return handle_chat_interrupt_command(
                routes, &task_id, method, path, principal, request_id,
            )
            .await;
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/background-command/") {
        if !rest.is_empty() && !rest.contains('/') && method == Method::POST {
            let task_id = percent_decode_segment(rest)?;
            return handle_chat_background_command(
                routes, &task_id, method, path, headers, body, principal, request_id,
            )
            .await;
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/flow-trace/") {
        if !rest.is_empty() && !rest.contains('/') && matches!(method, &Method::GET | &Method::HEAD)
        {
            let task_id = percent_decode_segment(rest)?;
            return handle_chat_flow_trace(
                routes, &task_id, method, path, headers, principal, request_id,
            )
            .await;
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/tool-state/") {
        if !rest.is_empty() && !rest.contains('/') && method == Method::PATCH {
            let conv_id = percent_decode_segment(rest)?;
            return Some(
                handle_chat_tool_state(
                    routes, &conv_id, method, path, headers, body, principal, request_id,
                )
                .await,
            );
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/queue/") {
        if rest.is_empty() {
            return None;
        }
        let parts: Vec<&str> = rest.split('/').collect();
        return match parts.as_slice() {
            [raw_conv_id] => {
                let conv_id = percent_decode_segment(raw_conv_id)?;
                match *method {
                    Method::GET | Method::HEAD => Some(
                        handle_chat_queue_get(
                            routes, &conv_id, method, path, headers, principal, request_id,
                        )
                        .await,
                    ),
                    Method::DELETE => {
                        handle_chat_queue_clear(
                            routes, &conv_id, method, path, query, principal, request_id,
                        )
                        .await
                    }
                    _ => None,
                }
            }
            [raw_conv_id, raw_queue_id] => {
                if method != Method::DELETE {
                    return None;
                }
                let conv_id = percent_decode_segment(raw_conv_id)?;
                let queue_id = percent_decode_segment(raw_queue_id)?;
                handle_chat_queue_remove(
                    routes, &conv_id, &queue_id, query, method, path, principal, request_id,
                )
                .await
            }
            _ => None,
        };
    }

    if path == "/api/v4/conversations" {
        return match *method {
            Method::GET | Method::HEAD => Some(
                handle_list_conversations(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await,
            ),
            Method::POST => Some(
                supervision::handle_create_conversation(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await,
            ),
            _ => None,
        };
    }
    let rest = path.strip_prefix("/api/v4/conversations/")?;
    if rest.is_empty() {
        return None;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        ["snapshot"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                supervision::handle_conversations_snapshot(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await,
            )
        }
        ["watches"] => match *method {
            Method::GET | Method::HEAD => Some(
                supervision::handle_list_watches(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await,
            ),
            Method::POST => Some(
                supervision::handle_create_watch(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await,
            ),
            _ => None,
        },
        ["watches", raw_watch_id] => {
            if method != Method::DELETE {
                return None;
            }
            let watch_id = percent_decode_segment(raw_watch_id)?;
            Some(
                supervision::handle_delete_watch(
                    routes, &watch_id, method, path, principal, request_id,
                )
                .await,
            )
        }
        ["watch-events"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                supervision::handle_watch_events_sse(
                    routes, method, path, query, principal, request_id,
                )
                .await,
            )
        }
        ["search"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_search_conversations(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id] => {
            if RESERVED_CONVERSATION_SINGLE_SEGMENTS.contains(raw_conv_id) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            match *method {
                Method::GET | Method::HEAD => Some(
                    handle_get_conversation(
                        routes, &conv_id, method, path, query, headers, principal, request_id,
                    )
                    .await,
                ),
                Method::DELETE => {
                    handle_delete_conversation(
                        routes, &conv_id, method, path, headers, principal, request_id,
                    )
                    .await
                }
                _ => None,
            }
        }
        [raw_conv_id, "preview"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_conversation_preview(
                    routes, &conv_id, method, path, headers, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "tail"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                supervision::handle_conversation_tail(
                    routes, &conv_id, method, path, query, headers, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "intervene"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                supervision::handle_intervene_conversation(
                    routes, &conv_id, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "export"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_export_conversation(
                    routes, &conv_id, method, path, query, headers, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "sync"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            handle_sync_snapshot(
                routes, &conv_id, method, query, headers, principal, request_id,
            )
            .await
        }
        [raw_conv_id, "messages", "by-id", raw_msg_id, "activity"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let msg_id = percent_decode_segment(raw_msg_id)?;
            Some(
                handle_message_activity(
                    routes, &conv_id, &msg_id, method, path, headers, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "compactions"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_list_compactions(
                    routes, &conv_id, method, path, headers, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "compactions", raw_archive_id] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let archive_id = percent_decode_segment(raw_archive_id)?;
            handle_get_compaction(
                routes,
                &conv_id,
                &archive_id,
                method,
                path,
                query,
                headers,
                principal,
                request_id,
            )
            .await
        }
        [raw_conv_id, "title"] => {
            if method != Method::PATCH {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_rename_conversation(
                    routes, &conv_id, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "settings"] => {
            if method != Method::PATCH {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_patch_settings(
                    routes, &conv_id, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "restore"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_restore_conversation(
                    routes, &conv_id, method, path, headers, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "clone"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_clone_conversation(
                    routes, &conv_id, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        ["config", "resolve"] => {
            if method != Method::POST {
                return None;
            }
            Some(handle_resolve_config(
                method, path, headers, body, principal, request_id,
            ))
        }
        ["settings", "resolve"] => {
            if method != Method::POST {
                return None;
            }
            Some(handle_resolve_settings(
                method, path, headers, body, principal, request_id,
            ))
        }
        [raw_conv_id, "settings", "resolve"] => {
            if method != Method::PATCH {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_patch_resolved_settings(
                    routes, &conv_id, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        ["branches", "classify"] => {
            if method != Method::POST {
                return None;
            }
            Some(handle_classify_branch(
                method, path, headers, body, principal, request_id,
            ))
        }
        [raw_conv_id, "turns", "settled"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            handle_append_settled_turn_v3(
                routes, &conv_id, method, headers, body, principal, request_id,
            )
            .await
        }
        [raw_conv_id, "turns", "delete"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_delete_turns_v3(
                    routes, &conv_id, method, headers, body, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "turns", raw_turn_id, "lanes"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            Some(
                handle_create_lane_v3(
                    routes, &conv_id, &turn_id, method, headers, body, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "turns", raw_turn_id, "lanes", raw_lane_id] => {
            if method != Method::DELETE {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            let lane_id = percent_decode_segment(raw_lane_id)?;
            Some(
                handle_delete_lane_v3(
                    routes, &conv_id, &turn_id, &lane_id, method, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "queue"] => {
            if method != Method::DELETE {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            handle_chat_queue_clear(routes, &conv_id, method, path, query, principal, request_id)
                .await
        }
        [raw_conv_id, "queue", raw_queue_id] => {
            if method != Method::DELETE {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let queue_id = percent_decode_segment(raw_queue_id)?;
            handle_queue_cancel_v3(
                routes, &conv_id, &queue_id, query, method, principal, request_id,
            )
            .await
        }
        [raw_conv_id, "compact"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            handle_compact_conversation(
                routes, &conv_id, method, path, headers, body, principal, request_id,
            )
            .await
        }
        [raw_conv_id, "clear-session"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            session_clear::handle_clear_session(
                routes, &conv_id, method, path, headers, body, principal, request_id,
            )
            .await
        }
        [raw_conv_id, "compact", "scheduled", raw_req_id] => {
            if method != Method::DELETE {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let req_id = percent_decode_segment(raw_req_id)?;
            handle_cancel_scheduled_compaction(
                routes, &conv_id, &req_id, method, path, principal, request_id,
            )
            .await
        }
        [raw_conv_id, "turns", "rounds"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            Some(
                handle_turn_round_directory(routes, &conv_id, method, query, principal, request_id)
                    .await,
            )
        }
        [raw_conv_id, "turns", "history"] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            handle_turn_history_page(
                routes, &conv_id, method, query, headers, principal, request_id,
            )
            .await
        }
        [raw_conv_id, "turns", raw_turn_id] => {
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            match *method {
                Method::GET | Method::HEAD => {
                    handle_turn_read(
                        routes, &conv_id, &turn_id, method, headers, principal, request_id,
                    )
                    .await
                }
                Method::PATCH => {
                    handle_update_turn_v3(
                        routes, &conv_id, &turn_id, method, headers, body, principal, request_id,
                    )
                    .await
                }
                _ => None,
            }
        }
        [raw_conv_id, "turns", raw_turn_id, "perception"] => {
            if method != Method::POST {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            Some(
                handle_record_perception_v3(
                    routes, &conv_id, &turn_id, method, headers, body, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "turns", raw_turn_id, "usage-recovery"] => {
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            match *method {
                Method::GET | Method::HEAD => {
                    handle_usage_recovery_get_v3(
                        routes, &conv_id, &turn_id, method, principal, request_id,
                    )
                    .await
                }
                Method::POST => {
                    handle_usage_recovery_post_v3(
                        routes, &conv_id, &turn_id, method, headers, body, principal, request_id,
                    )
                    .await
                }
                _ => None,
            }
        }
        [raw_conv_id, "turns", raw_turn_id, "tool-results", raw_round] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            let Ok(round_idx) = raw_round.parse::<i64>() else {
                return None;
            };
            Some(
                handle_turn_tool_result(
                    routes, &conv_id, &turn_id, round_idx, method, query, principal, request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "turns", raw_turn_id, "images", raw_img_idx] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            let Ok(img_idx) = raw_img_idx.parse::<i64>() else {
                return None;
            };
            Some(
                handle_turn_image(
                    routes, &conv_id, &turn_id, img_idx, method, query, headers, principal,
                    request_id,
                )
                .await,
            )
        }
        [raw_conv_id, "turns", raw_turn_id, "tool-effects", raw_op_id] => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            let op_id = percent_decode_segment(raw_op_id)?;
            handle_turn_tool_effect(
                routes, &conv_id, &turn_id, &op_id, method, query, principal, request_id,
            )
            .await
        }
        _ => None,
    }
}

// ── Query-string helpers ──────────────────────────────────────────────

fn parse_query_multi(query: Option<&str>) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Some(query) = query else {
        return map;
    };
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        map.entry(key.into_owned())
            .or_default()
            .push(value.into_owned());
    }
    map
}

fn query_first<'a>(params: &'a BTreeMap<String, Vec<String>>, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(|values| values.first())
        .map(String::as_str)
}

fn parse_window_args(params: &BTreeMap<String, Vec<String>>) -> (i64, Option<i64>) {
    let window = query_first(params, "window")
        .and_then(|raw| {
            if raw.is_empty() {
                None
            } else {
                raw.parse::<i64>().ok()
            }
        })
        .unwrap_or(0)
        .clamp(0, MAX_WINDOW);
    let before = query_first(params, "before_seq").and_then(|raw| raw.parse::<i64>().ok());
    (window, before)
}

// ── Metadata & document projection (mirrors packages/tofu-front-rs/host/src/routes/conversations.rs) ──

pub(super) fn public_settings(settings: Option<&Value>, sidebar: bool) -> Value {
    let vocab = settings_vocabulary();
    let mut out = Map::new();
    if let Some(obj) = settings.and_then(Value::as_object) {
        for (key, value) in obj {
            if vocab.private_keys.contains(key) {
                continue;
            }
            if sidebar && !vocab.catalog_set.contains(key) {
                continue;
            }
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

fn int_field(map: &Map<String, Value>, key: &str) -> i64 {
    match map.get(key) {
        Some(Value::Number(num)) => num
            .as_i64()
            .or_else(|| num.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(true)) => 1,
        _ => 0,
    }
}

fn str_field(map: &Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn project_metadata(metadata: &Map<String, Value>, sidebar: bool) -> Map<String, Value> {
    let raw_title = str_field(metadata, "title");
    let title = if sidebar {
        raw_title.chars().take(200).collect()
    } else {
        raw_title
    };
    let mut out = Map::new();
    out.insert("id".to_owned(), Value::String(str_field(metadata, "id")));
    out.insert("title".to_owned(), Value::String(title));
    out.insert(
        "msgCount".to_owned(),
        Value::from(int_field(metadata, "msg_count")),
    );
    out.insert(
        "createdAt".to_owned(),
        Value::from(int_field(metadata, "created_at")),
    );
    out.insert(
        "updatedAt".to_owned(),
        Value::from(int_field(metadata, "updated_at")),
    );
    out.insert(
        "settings".to_owned(),
        public_settings(metadata.get("settings"), sidebar),
    );
    out.insert("rev".to_owned(), Value::from(int_field(metadata, "rev")));
    out
}

fn project_full_document(document: &Map<String, Value>) -> Map<String, Value> {
    let empty_meta = Map::new();
    let metadata = document
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(&empty_meta);
    let mut out = project_metadata(metadata, false);
    let messages = document
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_messages = !messages.is_empty();
    out.insert("messages".to_owned(), Value::Array(messages));
    if let Some(page) = document.get("message_page").and_then(Value::as_object) {
        let total = int_field(page, "total_count");
        let start = int_field(page, "start").max(0);
        let end = int_field(page, "end").max(start);
        out.insert("windowed".to_owned(), Value::Bool(true));
        out.insert("trimmed".to_owned(), Value::Bool(false));
        out.insert("totalCount".to_owned(), Value::from(total));
        out.insert(
            "firstLoadedSeq".to_owned(),
            if has_messages {
                Value::from(start)
            } else {
                Value::Null
            },
        );
        out.insert(
            "lastLoadedSeq".to_owned(),
            if has_messages {
                Value::from(end - 1)
            } else {
                Value::Null
            },
        );
        out.insert("hasMore".to_owned(), Value::Bool(start > 0));
    }
    out
}

fn apply_window(
    mut full: Map<String, Value>,
    window: i64,
    before: Option<i64>,
) -> Map<String, Value> {
    if full.get("windowed").and_then(Value::as_bool) == Some(true) || window <= 0 {
        return full;
    }
    let messages = full
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = messages.len() as i64;
    let end = before.map(|b| b.clamp(0, total)).unwrap_or(total);
    let start = (end - window).max(0);
    let selected: Vec<Value> = messages[start as usize..end as usize].to_vec();
    let has_selected = !selected.is_empty();
    full.insert("messages".to_owned(), Value::Array(selected));
    full.insert("windowed".to_owned(), Value::Bool(true));
    full.insert("trimmed".to_owned(), Value::Bool(false));
    full.insert("totalCount".to_owned(), Value::from(total));
    full.insert(
        "firstLoadedSeq".to_owned(),
        if has_selected {
            Value::from(start)
        } else {
            Value::Null
        },
    );
    full.insert(
        "lastLoadedSeq".to_owned(),
        if has_selected {
            Value::from(end - 1)
        } else {
            Value::Null
        },
    );
    full.insert("hasMore".to_owned(), Value::Bool(start > 0));
    full
}

fn parse_message_page(
    document: &Map<String, Value>,
    message_count: i64,
    before_sequence: Option<i64>,
) -> Result<(i64, i64), RouteStorageError> {
    let malformed = || {
        RouteStorageError::new(
            "database_protocol_error",
            "conversation message page is malformed",
            false,
            None,
            Some("conversation.get".to_owned()),
        )
    };
    let page = document
        .get("message_page")
        .and_then(Value::as_object)
        .ok_or_else(malformed)?;
    let start = page
        .get("start")
        .and_then(Value::as_i64)
        .ok_or_else(malformed)?;
    let end = page
        .get("end")
        .and_then(Value::as_i64)
        .ok_or_else(malformed)?;
    let total = page
        .get("total_count")
        .and_then(Value::as_i64)
        .ok_or_else(malformed)?;
    if !(0 <= start && start <= end && end <= total && end - start == message_count) {
        return Err(malformed());
    }
    let expected_end = before_sequence.unwrap_or(total);
    if end != expected_end {
        return Err(RouteStorageError::new(
            "database_conflict",
            "conversation transcript changed during a windowed read",
            false,
            None,
            Some("conversation.get".to_owned()),
        ));
    }
    Ok((start, total))
}

fn malformed_conversation_get(message: &str) -> RouteStorageError {
    RouteStorageError::new(
        "database_protocol_error",
        message,
        false,
        None,
        Some("conversation.get".to_owned()),
    )
}

pub(super) async fn get_document(
    routes: &NativeRoutes,
    conv_id: &str,
    user_id: i64,
    window: i64,
    before: Option<i64>,
) -> Result<Option<Map<String, Value>>, RouteStorageError> {
    if window > 0 {
        let mut payload = Map::new();
        payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        payload.insert("user_id".to_owned(), Value::from(user_id));
        payload.insert("derive_messages".to_owned(), Value::Bool(true));
        payload.insert("message_window".to_owned(), Value::from(window));
        if let Some(before) = before {
            payload.insert("before_sequence".to_owned(), Value::from(before));
        }
        let result = routes.query("conversation.get", payload).await?;
        return Ok(result.as_object().cloned());
    }

    // Complete read: start with a bounded `MAX_WINDOW` page (still 1 RPC when
    // `total <= MAX_WINDOW` and it fits) instead of an unwindowed read that can
    // fail-first at the authority payload bound. Stitch older pages with a
    // rev-pinned cursor, falling back to a 1-message tail probe and page-size
    // halving on `is_resource_bound_refusal()`.
    let query_window = |page_window: i64, before_seq: Option<i64>| {
        let mut payload = Map::new();
        payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        payload.insert("user_id".to_owned(), Value::from(user_id));
        payload.insert("derive_messages".to_owned(), Value::Bool(true));
        payload.insert("message_window".to_owned(), Value::from(page_window));
        if let Some(seq) = before_seq {
            payload.insert("before_sequence".to_owned(), Value::from(seq));
        }
        payload
    };

    let (first_val, used_probe) = match routes
        .query("conversation.get", query_window(MAX_WINDOW, None))
        .await
    {
        Ok(value) => (value, false),
        Err(error) if error.is_resource_bound_refusal() => {
            // Tail probe (1 message) to get authoritative `total_count` and
            // avoid repeated overshooting refusals when shrinking `page_size`.
            let probe_val = routes
                .query("conversation.get", query_window(1, None))
                .await?;
            (probe_val, true)
        }
        Err(error) => return Err(error),
    };
    let Some(mut first_doc) = first_val.as_object().cloned() else {
        return Ok(None);
    };
    let first_msgs_len = first_doc
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            malformed_conversation_get("conversation transcript projection is malformed")
        })?
        .len() as i64;
    let (first_start, first_total) = parse_message_page(&first_doc, first_msgs_len, None)?;
    if first_start == 0 {
        first_doc.remove("message_page");
        return Ok(Some(first_doc));
    }

    let stitched_metadata = first_doc
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| {
            malformed_conversation_get("conversation metadata projection is malformed")
        })?;
    let pinned_rev = stitched_metadata
        .get("rev")
        .and_then(Value::as_i64)
        .ok_or_else(|| malformed_conversation_get("conversation revision is malformed"))?;
    let pinned_total = first_total;
    let first_msgs = match first_doc.remove("messages") {
        Some(Value::Array(msgs)) => msgs,
        _ => {
            return Err(malformed_conversation_get(
                "conversation transcript projection is malformed",
            ));
        }
    };

    let mut page_size = if used_probe {
        (first_total / 2).clamp(1, (MAX_WINDOW / 2).max(1))
    } else {
        MAX_WINDOW
    };
    let mut before_seq = first_start;
    let mut windows: Vec<Vec<Value>> = vec![first_msgs];

    loop {
        let req_window = page_size.min(before_seq);
        let win_val = match routes
            .query(
                "conversation.get",
                query_window(req_window, Some(before_seq)),
            )
            .await
        {
            Ok(value) => value,
            Err(error) if error.is_resource_bound_refusal() && req_window > 1 => {
                page_size = (req_window / 2).max(1);
                continue;
            }
            Err(error) => return Err(error),
        };
        let Some(win_doc) = win_val.as_object() else {
            return Ok(None);
        };
        let meta = win_doc
            .get("metadata")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                malformed_conversation_get("conversation metadata projection is malformed")
            })?;
        let msgs = win_doc
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                malformed_conversation_get("conversation transcript projection is malformed")
            })?;
        let (start, win_total) = parse_message_page(win_doc, msgs.len() as i64, Some(before_seq))?;
        let rev = meta
            .get("rev")
            .and_then(Value::as_i64)
            .ok_or_else(|| malformed_conversation_get("conversation revision is malformed"))?;
        // Historical pages strictly below `pinned_total` remain consistent
        // while live tail streaming advances `rev` or appends new turns
        // past `pinned_total`. Reject only truncation/rewind or mismatched
        // page boundaries (already enforced by `parse_message_page`).
        if rev < pinned_rev || win_total < pinned_total {
            return Err(RouteStorageError::new(
                "database_conflict",
                "conversation changed during a windowed read",
                false,
                None,
                Some("conversation.get".to_owned()),
            ));
        }
        windows.push(msgs.clone());
        if start == 0 {
            break;
        }
        before_seq = start;
    }

    let mut all_messages = Vec::new();
    for page in windows.into_iter().rev() {
        all_messages.extend(page);
    }
    let mut out = Map::new();
    out.insert("metadata".to_owned(), Value::Object(stitched_metadata));
    out.insert("messages".to_owned(), Value::Array(all_messages));
    Ok(Some(out))
}

async fn live_busy_conversation_ids(routes: &NativeRoutes, user_id: i64) -> BTreeSet<String> {
    // Best-effort durable-worker active conversation lookup matching
    // `packages/tofu-front-rs/host/src/routes/conversations.rs` +
    // `packages/tofu-core-utils/src`.
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(user_id));
    payload.insert("task_kinds".to_owned(), json!([CONVERSATION_TASK_KIND]));
    let Ok(Value::Array(rows)) = routes.query("worker_job.active.list", payload).await else {
        return BTreeSet::new();
    };
    let mut busy = BTreeSet::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        if obj.get("userId").and_then(Value::as_i64) != Some(user_id) {
            continue;
        }
        if let Some(conv_id) = obj
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            busy.insert(conv_id.to_owned());
        }
    }
    busy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_vocabulary_derives_catalog_and_private_keys_from_contracts() {
        let vocab = settings_vocabulary();
        assert!(vocab.catalog_set.contains("folderId"));
        assert!(vocab.catalog_set.contains("projectPath"));
        assert!(vocab.catalog_set.contains("pinned"));
        assert!(!vocab.catalog_set.contains("model"));
        assert!(vocab.private_keys.contains("_mcpWireDeclarations"));
        assert!(vocab.private_keys.contains("_portableImport"));
    }

    #[test]
    fn public_settings_strips_private_keys_and_filters_sidebar() {
        let raw = json!({
            "folderId": "f1",
            "model": "gpt",
            "_mcpWireDeclarations": "secret",
            "_portableImport": true,
        });
        let full = public_settings(Some(&raw), false);
        assert_eq!(full, json!({"folderId": "f1", "model": "gpt"}));
        let sidebar = public_settings(Some(&raw), true);
        assert_eq!(sidebar, json!({"folderId": "f1"}));
    }

    #[test]
    fn adapt_turn_read_backfills_observation_attempt_id_and_drops_legacy_attribution() {
        let mut turn = json!({
            "turnId": "t1",
            "actor": "assistant",
            "status": "completed",
            "projection": {
                "content": "done",
                "timingTrace": {
                    "clientObservations": [{"kind": "firstPaint"}]
                },
                "lastRoundUsage": {
                    "inputTokens": 10,
                    "subscriptionProvider": "leaked",
                    "accountId": "acct-1"
                }
            }
        });
        adapt_turn_read(&mut turn);
        assert_eq!(
            turn["projection"]["timingTrace"]["clientObservations"][0]["attemptId"],
            json!("")
        );
        assert!(turn["projection"]["lastRoundUsage"]
            .get("subscriptionProvider")
            .is_none());
        assert!(turn["projection"]["lastRoundUsage"]
            .get("accountId")
            .is_none());
        assert_eq!(
            turn["projection"]["lastRoundUsage"]["inputTokens"],
            json!(10)
        );
    }

    #[test]
    fn adapt_turn_read_folds_legacy_top_level_initiator_into_origin() {
        let mut operator_turn = json!({
            "turnId": "t-op",
            "actor": "virtual_user",
            "status": "completed",
            "projection": {
                "content": "repair notice",
                "initiator": "operator",
                "_fromConv": "conv-root",
            }
        });
        adapt_turn_read(&mut operator_turn);
        assert!(operator_turn["projection"].get("initiator").is_none());
        assert_eq!(
            operator_turn["projection"]["origin"],
            json!({
                "blockId": "origin",
                "initiator": "operator",
                "sourceConversationId": "conv-root",
            })
        );

        let mut existing_origin = json!({
            "turnId": "t-existing",
            "actor": "human",
            "status": "completed",
            "projection": {
                "content": "proactive wake",
                "initiator": "proactive",
                "origin": {"initiator": "proactive"}
            }
        });
        adapt_turn_read(&mut existing_origin);
        assert!(existing_origin["projection"].get("initiator").is_none());
        assert_eq!(
            existing_origin["projection"]["origin"],
            json!({"blockId": "origin", "initiator": "proactive"})
        );
    }

    #[test]
    fn adapt_turn_read_enforces_wire_hygiene_for_legacy_stored_turns() {
        let mut turn = json!({
            "turnId": "t-hygiene",
            "actor": "assistant",
            "status": "completed",
            "projection": {
                "content": "Coordinator wake body",
                "text": "Coordinator wake body",
                "_steerFallback": true,
                "author": {"actor": "virtual_user", "origin": {"initiator": "coordinator_wake"}},
                "origin": {"initiator": "coordinator_wake"},
                "_userSteerInjects": [{
                    "blockId": "injection:user-steer:cmd-1",
                    "count": 1,
                    "deliveryState": "delivered",
                    "previews": [{"text": "[Worker Settlement Notice]"}],
                    "author": {"actor": "virtual_user", "origin": {"initiator": "coordinator_wake"}}
                }],
                "toolRounds": [{
                    "toolCallId": "tc-1",
                    "toolName": "bash",
                    "status": "rejected",
                    "_rejected": {"kind": "tool_schema_rejected", "attempted": "x".repeat(320)},
                    "rejection": {"kind": "tool_schema_rejected", "attempted": "y".repeat(320)}
                }]
            }
        });
        adapt_turn_read(&mut turn);
        let proj = &turn["projection"];
        assert!(proj.get("text").is_none());
        assert!(proj.get("author").is_none());
        assert!(proj.get("_steerFallback").is_none());
        assert_eq!(
            proj["origin"],
            json!({"blockId": "origin", "initiator": "proactive"})
        );
        assert_eq!(
            proj["_userSteerInjects"][0]["author"],
            json!({
                "actor": "virtual_user",
                "text": "[Worker Settlement Notice]",
                "origin": {"blockId": "origin", "initiator": "proactive"}
            })
        );
        assert_eq!(
            proj["toolRounds"][0]["_rejected"]["attempted"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            256
        );
        assert_eq!(
            proj["toolRounds"][0]["rejection"]["attempted"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            256
        );
    }

    #[test]
    fn normalize_public_turn_materializes_terminal_segments_and_preserves_live_turns() {
        let mut settled = json!({
            "turnId": "t1",
            "actor": "human",
            "status": "completed",
            "projection": {"content": "hello"}
        });
        assert!(normalize_public_turn(&mut settled));
        assert_eq!(
            settled["projection"]["segments"],
            json!([{
                "blockId": "text:terminal",
                "deliverable": true,
                "terminal": true,
                "text": "hello",
                "type": "text"
            }])
        );

        let mut live = json!({
            "turnId": "t2",
            "actor": "assistant",
            "status": "running",
            "projection": {"content": "streaming"}
        });
        let before = live.clone();
        assert!(normalize_public_turn(&mut live));
        assert_eq!(live, before);
    }

    #[test]
    fn archived_projection_with_notes_and_missing_tool_round_uses_legacy_assembly() {
        let mut turn = json!({
            "turnId": "archived-timeline",
            "actor": "assistant",
            "status": "completed",
            "projection": {
                "content": "Archived answer",
                "segments": [
                    {"type": "system_note", "noteKind": "system-intervention",
                     "blockId": "historical-note", "text": "A preserved note",
                     "action": "continue"},
                    {"type": "system_note", "noteKind": "session-context",
                     "text": "A note without an ID"},
                ],
                "toolRounds": [{
                    "toolName": "read_files", "toolCallId": "archived-read",
                    "status": "done", "llmRound": 1,
                    "toolContent": "Saved tool result",
                    "assistantContent": "Before the saved tool",
                    "thinking": "Saved reasoning",
                }],
            },
        });
        assert!(
            normalize_public_turn(&mut turn) || snapshot_projection::normalize_legacy(&mut turn)
        );
        let segments = turn["projection"]["segments"].as_array().unwrap();
        assert_eq!(segments.len(), 6, "{segments:?}");
        assert_eq!(segments[0]["text"], "Saved reasoning");
        assert_eq!(segments[1]["text"], "Before the saved tool");
        assert_eq!(segments[2]["id"], "archived-read");
        assert_eq!(segments[3]["blockId"], "historical-note");
        assert_eq!(segments[3]["action"], "continue");
        assert_eq!(segments[4]["noteKind"], "session-context");
        assert_eq!(segments[5]["text"], "Archived answer");
        assert_eq!(segments[5]["blockId"], "text:terminal");
    }

    #[test]
    fn blake2s_owner_scope_matches_golden_vectors() {
        assert_eq!(
            turn_image_owner_scope(1, "conv-1"),
            "522fa7558dd7a0475b345859"
        );
        assert_eq!(
            turn_image_owner_scope(7, "conv"),
            "1036b372ac269774a405c9b8"
        );
        let long_cn = format!("中文会话-{}", "x".repeat(80));
        assert_eq!(
            turn_image_owner_scope(42, &long_cn),
            "f4995c5b1a3fff0a1e90cd6a"
        );
    }

    #[test]
    fn resolve_conv_config_canonicalises_legacy_presets_and_plan_precedence() {
        let mut ov = Map::new();
        ov.insert("model".to_owned(), json!("high"));
        ov.insert("planMode".to_owned(), json!(true));
        ov.insert("autopilot".to_owned(), json!(true));
        let cfg = resolve_conv_config_map(&Map::new(), &ov, &Map::new(), true);
        assert_eq!(cfg["model"], json!("aws.claude-opus-4.7"));
        assert_eq!(cfg["thinkingDepth"], json!("high"));
        assert_eq!(cfg["planMode"], json!(true));
        assert_eq!(cfg["autopilot"], json!(false));
        assert_eq!(cfg["humanGuidanceEnabled"], json!(true));
    }

    #[test]
    fn base64_decoder_and_mime_sniffer_roundtrip() {
        // 4-byte PNG signature + 4 zero bytes -> "iVBORwAAAAA="
        let raw = decode_standard_base64("iVBORwAAAAA=").expect("valid b64");
        assert_eq!(sniff_image_mime(&raw), Some("image/png"));
        assert!(decode_standard_base64("not base64!").is_none());
    }
}
