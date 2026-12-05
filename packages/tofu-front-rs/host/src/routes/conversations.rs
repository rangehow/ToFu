//! Native Rust handlers for API v4 conversation, compaction, queue & turn routes:
//! - `GET` / `HEAD` `/api/v4/conversations` (mirrors `routes/conversations.py:list_convs`)
//! - `GET` / `HEAD` `/api/v4/conversations/search` (mirrors `routes/conversations_search.py`)
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}` (mirrors `routes/conversations.py:get_conv`)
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
    http_idempotency_command_id, if_none_match_matches, is_split_execution, is_strict_int,
    json_bytes_response, native_error_response, native_storage_error_response, now_millis,
    optional_bool, optional_str, parse_json_body, percent_decode_segment, random_hex,
    require_owner_id, sort_json_value, v4_bad_request, v4_conditional_read_response, v4_conflict,
    v4_envelope_json, v4_forbidden, v4_json_response, v4_not_found, v4_problem, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, ETAG};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

mod reference_export;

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

const RESERVED_CONVERSATION_SINGLE_SEGMENTS: [&str; 2] = ["pending-resume", "search"];

/// Public projection fields from `lib/turn_projection_patch.py:PUBLIC_PROJECTION_FIELDS`.
const PUBLIC_PROJECTION_FIELDS: &[&str] = &[
    "content",
    "thinking",
    "toolRounds",
    "segments",
    "usage",
    "usageComplete",
    "apiRounds",
    "cost",
    "lastRoundUsage",
    "model",
    "preset",
    "providerId",
    "routeSnapshot",
    "thinkingDepth",
    "modifiedFiles",
    "modifiedFileList",
    "modifiedFilesTruncated",
    "fileChanges",
    "todoState",
    "waitingOn",
    "fallbackModel",
    "fallbackFrom",
    "fallbackReason",
    "fallbackKind",
    "translatedContent",
    "originalContent",
    "translation",
    "timestamp",
    "images",
    "attachments",
    "videos",
    "pdfTexts",
    "convRefs",
    "replyQuotes",
    "_branchLanes",
    "orchestration",
    "provenance",
    "_inboxInjects",
    "_peerInjects",
    "_userSteerInjects",
    "_bgCommandInjects",
    "backgroundCommand",
    "_stallNudges",
    "origin",
    "contextSnapshot",
    "compaction",
    "imageGeneration",
    "proposedPlan",
    "planExecution",
    "usageRecovery",
    "activityTimeline",
    "timingTrace",
    "rolledBack",
];

const SIDECAR_BLOCK_FIELDS: &[(&str, &str)] = &[
    ("origin", "origin"),
    ("contextSnapshot", "turn-context"),
    ("compaction", "compaction"),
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
        // Matches `lib/conversation_sync/settings_policy.py:PRIVATE_CONVERSATION_SETTING_KEYS`.
        private_keys.insert("_portableImport".to_owned());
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
    if let Some(rest) = path.strip_prefix("/api/v4/conversations/") {
        if rest.is_empty() {
            return false;
        }
        let parts: Vec<&str> = rest.split('/').collect();
        return match parts.as_slice() {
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
            [raw_id, "restore"] | [raw_id, "clone"] | [raw_id, "compact"] => {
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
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
        ).await;
    }
    if path == "/api/v4/chat/human-response" {
        if method != Method::POST {
            return None;
        }
        return handle_chat_human_response(
            routes, method, path, headers, body, principal, request_id,
        ).await;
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
            return handle_chat_interrupt_command(routes, &task_id, method, path, principal, request_id).await;
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/chat/background-command/") {
        if !rest.is_empty() && !rest.contains('/') && method == Method::POST {
            let task_id = percent_decode_segment(rest)?;
            return handle_chat_background_command(
                routes, &task_id, method, path, headers, body, principal, request_id,
            ).await;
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
                            routes, &conv_id, method, path, principal, request_id,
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
                    routes, &conv_id, &queue_id, method, path, principal, request_id,
                )
                .await
            }
            _ => None,
        };
    }

    if path == "/api/v4/conversations" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        return Some(
            handle_list_conversations(routes, method, path, query, headers, principal, request_id)
                .await,
        );
    }
    let rest = path.strip_prefix("/api/v4/conversations/")?;
    if rest.is_empty() {
        return None;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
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
            handle_sync_snapshot(routes, &conv_id, method, query, principal, request_id).await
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
        [raw_conv_id, "queue", raw_queue_id] => {
            if method != Method::DELETE {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let queue_id = percent_decode_segment(raw_queue_id)?;
            handle_queue_cancel_v3(routes, &conv_id, &queue_id, method, principal, request_id).await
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
            handle_turn_history_page(routes, &conv_id, method, query, principal, request_id).await
        }
        [raw_conv_id, "turns", raw_turn_id] => {
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            match *method {
                Method::GET | Method::HEAD => {
                    handle_turn_read(routes, &conv_id, &turn_id, method, principal, request_id)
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

// ── Metadata & document projection (mirrors routes/conversations.py) ──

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

    // Complete read: single RPC when it fits, else rev-pinned windowed stitching
    // matching `lib/conversations/repository.py:ConversationRepository.get_complete`.
    let mut full_payload = Map::new();
    full_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    full_payload.insert("user_id".to_owned(), Value::from(user_id));
    full_payload.insert("derive_messages".to_owned(), Value::Bool(true));
    match routes.query("conversation.get", full_payload).await {
        Ok(value) => return Ok(value.as_object().cloned()),
        Err(error) if error.is_resource_bound_refusal() => {}
        Err(error) => return Err(error),
    }

    // Tail probe (1 message) to get authoritative total_count.
    let mut probe_payload = Map::new();
    probe_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    probe_payload.insert("user_id".to_owned(), Value::from(user_id));
    probe_payload.insert("derive_messages".to_owned(), Value::Bool(true));
    probe_payload.insert("message_window".to_owned(), Value::from(1));
    let probe_val = routes.query("conversation.get", probe_payload).await?;
    let Some(probe_doc) = probe_val.as_object() else {
        return Ok(None);
    };
    let probe_msgs = probe_doc
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RouteStorageError::new(
                "database_protocol_error",
                "conversation transcript projection is malformed",
                false,
                None,
                Some("conversation.get".to_owned()),
            )
        })?;
    let (_, total) = parse_message_page(probe_doc, probe_msgs.len() as i64, None)?;
    if total == 0 {
        let mut out = Map::new();
        out.insert(
            "metadata".to_owned(),
            probe_doc
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );
        out.insert("messages".to_owned(), Value::Array(Vec::new()));
        return Ok(Some(out));
    }

    let mut page_size = (total / 2).clamp(1, MAX_WINDOW);
    let mut before_seq = total;
    let mut stitched_metadata: Option<Map<String, Value>> = None;
    let mut pinned_rev: Option<i64> = None;
    let mut pinned_total: Option<i64> = None;
    let mut windows: Vec<Vec<Value>> = Vec::new();

    loop {
        let mut win_payload = Map::new();
        win_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        win_payload.insert("user_id".to_owned(), Value::from(user_id));
        win_payload.insert("derive_messages".to_owned(), Value::Bool(true));
        win_payload.insert("message_window".to_owned(), Value::from(page_size));
        win_payload.insert("before_sequence".to_owned(), Value::from(before_seq));
        let win_val = match routes.query("conversation.get", win_payload).await {
            Ok(value) => value,
            Err(error) if error.is_resource_bound_refusal() && page_size > 1 => {
                page_size = (page_size / 2).max(1);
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
                RouteStorageError::new(
                    "database_protocol_error",
                    "conversation metadata projection is malformed",
                    false,
                    None,
                    Some("conversation.get".to_owned()),
                )
            })?;
        let msgs = win_doc
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                RouteStorageError::new(
                    "database_protocol_error",
                    "conversation transcript projection is malformed",
                    false,
                    None,
                    Some("conversation.get".to_owned()),
                )
            })?;
        let (start, win_total) = parse_message_page(win_doc, msgs.len() as i64, Some(before_seq))?;
        let rev = meta.get("rev").and_then(Value::as_i64).ok_or_else(|| {
            RouteStorageError::new(
                "database_protocol_error",
                "conversation revision is malformed",
                false,
                None,
                Some("conversation.get".to_owned()),
            )
        })?;
        let changed = match (pinned_rev, pinned_total) {
            (None, None) => {
                stitched_metadata = Some(meta.clone());
                pinned_rev = Some(rev);
                pinned_total = Some(win_total);
                start + (msgs.len() as i64) != win_total
            }
            (Some(prev_rev), Some(prev_total)) => rev != prev_rev || win_total != prev_total,
            _ => true,
        };
        if changed {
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
    out.insert(
        "metadata".to_owned(),
        Value::Object(stitched_metadata.unwrap_or_default()),
    );
    out.insert("messages".to_owned(), Value::Array(all_messages));
    Ok(Some(out))
}

async fn live_busy_conversation_ids(routes: &NativeRoutes, user_id: i64) -> BTreeSet<String> {
    // Best-effort durable-worker active conversation lookup matching
    // `routes/conversations.py:_live_busy_conversation_ids` +
    // `lib/durable_worker/activity.py:list_active_conversation_tasks`.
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

// ── GET /api/v4/conversations ─────────────────────────────────────────

async fn handle_list_conversations(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return v4_problem(
            method,
            StatusCode::UNAUTHORIZED,
            "permission",
            "Authentication required",
            "Authentication required. Send Authorization: Bearer tofu_live_\u{2026}",
            path,
            request_id,
        );
    };
    let params = parse_query_multi(query);
    if params.contains_key("full") {
        return v4_problem(
            method,
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Bad request",
            "Full transcript lists were removed; read one conversation or its v3 snapshot",
            path,
            request_id,
        );
    }
    let requested_limit = query_first(&params, "limit")
        .and_then(|raw| {
            if raw.is_empty() {
                None
            } else {
                raw.parse::<i64>().ok()
            }
        })
        .unwrap_or(0);
    let default_limit = if query_first(&params, "meta") == Some("1") {
        SIDEBAR_DEFAULT_LIMIT
    } else {
        DEFAULT_LIST_LIMIT
    };
    let limit = if requested_limit != 0 {
        requested_limit
    } else {
        default_limit
    }
    .clamp(1, MAX_LIST_LIMIT);

    let folder_id = query_first(&params, "folderId")
        .unwrap_or("")
        .trim()
        .to_owned();
    let before_raw = query_first(&params, "before")
        .unwrap_or("")
        .trim()
        .to_owned();
    let before_id = query_first(&params, "before_id")
        .unwrap_or("")
        .trim()
        .to_owned();
    if folder_id.chars().count() > 512 {
        return v4_problem(
            method,
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Bad request",
            "folderId is too long",
            path,
            request_id,
        );
    }
    if before_id.chars().count() > 256 {
        return v4_problem(
            method,
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Bad request",
            "before_id is too long",
            path,
            request_id,
        );
    }
    let before_updated_at = if before_raw.is_empty() {
        None
    } else {
        match before_raw.parse::<i64>() {
            Ok(value) if value >= 0 => Some(value),
            Ok(_) => {
                return v4_problem(
                    method,
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    "Bad request",
                    "before must be non-negative",
                    path,
                    request_id,
                );
            }
            Err(_) => {
                return v4_problem(
                    method,
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    "Bad request",
                    "before must be an integer",
                    path,
                    request_id,
                );
            }
        }
    };

    let vocab = settings_vocabulary();
    let mut storage_payload = Map::new();
    storage_payload.insert("user_id".to_owned(), Value::from(user_id));
    storage_payload.insert("catalog_page".to_owned(), Value::Bool(true));
    storage_payload.insert("include_messages".to_owned(), Value::Bool(false));
    storage_payload.insert(
        "order_by".to_owned(),
        Value::String("updated_at_desc".to_owned()),
    );
    storage_payload.insert("limit".to_owned(), Value::from(limit));
    storage_payload.insert(
        "before_id".to_owned(),
        Value::String(if before_updated_at.is_some() {
            before_id
        } else {
            String::new()
        }),
    );
    storage_payload.insert(
        "settings_keys".to_owned(),
        Value::Array(
            vocab
                .catalog_keys
                .iter()
                .map(|key| Value::String(key.clone()))
                .collect(),
        ),
    );
    if !folder_id.is_empty() {
        storage_payload.insert("folder_id".to_owned(), Value::String(folder_id));
    }
    if let Some(before) = before_updated_at {
        storage_payload.insert("before_updated_at".to_owned(), Value::from(before));
    }

    let result = match routes.query("conversation.list", storage_payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    };
    let Some(documents) = obj.get("items").and_then(Value::as_array) else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    };
    let Some(total_count) = obj.get("total_count").and_then(Value::as_i64) else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    };
    let Some(has_more) = obj.get("has_more").and_then(Value::as_bool) else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    };
    if total_count < documents.len() as i64 || documents.len() as i64 > limit {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    }

    let busy_ids = live_busy_conversation_ids(routes, user_id).await;
    let mut page_items: Vec<Value> = Vec::with_capacity(documents.len());
    for doc in documents {
        let Some(meta) = doc.get("metadata").and_then(Value::as_object) else {
            return v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "The server could not complete this API v4 request.",
                path,
                request_id,
            );
        };
        let mut projected = project_metadata(meta, true);
        if let Some(id) = projected.get("id").and_then(Value::as_str) {
            if busy_ids.contains(id) {
                projected.insert("busy".to_owned(), Value::Bool(true));
            }
        }
        page_items.push(Value::Object(projected));
    }

    let sorted_items = sort_json_value(&Value::Array(page_items));

    let mut page_obj = Map::new();
    page_obj.insert("hasMore".to_owned(), Value::Bool(has_more));
    page_obj.insert("totalCount".to_owned(), Value::from(total_count));
    if let Some(last) = sorted_items
        .as_array()
        .and_then(|items| items.last())
        .and_then(Value::as_object)
    {
        page_obj.insert(
            "nextBefore".to_owned(),
            last.get("updatedAt").cloned().unwrap_or_else(|| json!(0)),
        );
        page_obj.insert(
            "nextBeforeId".to_owned(),
            last.get("id").cloned().unwrap_or_else(|| json!("")),
        );
    }

    let mut data_obj = Map::new();
    data_obj.insert("items".to_owned(), sorted_items);
    data_obj.insert("page".to_owned(), Value::Object(page_obj));

    let prefetch_id = query_first(&params, "prefetch").unwrap_or("").trim();
    if !prefetch_id.is_empty() {
        let (window, before_seq) = parse_window_args(&params);
        match get_document(routes, prefetch_id, user_id, window, before_seq).await {
            Ok(Some(doc)) => {
                let projected = apply_window(project_full_document(&doc), window, before_seq);
                data_obj.insert("prefetched".to_owned(), Value::Object(projected));
            }
            Ok(None) => {
                data_obj.insert("prefetched".to_owned(), Value::Null);
            }
            Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
        }
    }

    // The cached representation includes pagination and optional prefetch data.
    let sorted_data = sort_json_value(&Value::Object(data_obj));
    let data_json = serde_json::to_string(&sorted_data).unwrap_or_else(|_| "{}".to_owned());
    let etag = hex::encode(Sha256::digest(data_json.as_bytes()));

    if if_none_match_matches(headers, &etag, false) {
        let mut response = Response::new(full_body(Bytes::new()));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        return response;
    }

    let body = v4_envelope_json(&data_json, request_id, now_millis()).into_bytes();
    let mut extra = Vec::with_capacity(2);
    if let Ok(value) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        extra.push((ETAG, value));
    }
    if let Ok(value) = HeaderValue::from_str(&total_count.to_string()) {
        extra.push((HEADER_X_TOTAL_COUNT, value));
    }
    json_bytes_response(
        method,
        StatusCode::OK,
        body,
        Some("private, max-age=5"),
        &extra,
    )
}

// ── GET /api/v4/conversations/{conversationId} ────────────────────────

#[allow(clippy::too_many_arguments)]
async fn handle_get_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return v4_problem(
            method,
            StatusCode::UNAUTHORIZED,
            "permission",
            "Authentication required",
            "Authentication required. Send Authorization: Bearer tofu_live_\u{2026}",
            path,
            request_id,
        );
    };
    let params = parse_query_multi(query);
    let (window, before) = parse_window_args(&params);
    let document = match get_document(routes, conv_id, user_id, window, before).await {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            return v4_problem(
                method,
                StatusCode::NOT_FOUND,
                "not_found",
                "Resource not found",
                "Conversation not found",
                path,
                request_id,
            );
        }
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let projected = Value::Object(apply_window(
        project_full_document(&document),
        window,
        before,
    ));
    v4_conditional_read_response(method, headers, &projected, request_id)
}

// ── GET /api/v4/conversations/{conversationId}/turns/rounds ───────────

async fn handle_turn_round_directory(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        );
    };
    let params = parse_query_multi(query);
    let lane = query_first(&params, "laneId")
        .unwrap_or("")
        .trim()
        .to_owned();
    let anchor = query_first(&params, "anchorTurnId")
        .unwrap_or("")
        .trim()
        .to_owned();
    if lane.is_empty() || lane.chars().count() > 128 || anchor.chars().count() > 128 {
        let field = if lane.is_empty() || lane.chars().count() > 128 {
            "laneId"
        } else {
            "anchorTurnId"
        };
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid laneId or anchorTurnId",
            Some(field),
            request_id,
        );
    }

    let parse_int = |name: &'static str,
                     default: Option<i64>,
                     min: i64,
                     max: i64|
     -> Result<i64, (String, &'static str)> {
        match query_first(&params, name) {
            None => match default {
                Some(value) => Ok(value),
                None => Err((format!("{name} is required"), name)),
            },
            Some(raw) => match raw.parse::<i64>() {
                Ok(value) if (min..=max).contains(&value) => Ok(value),
                _ => Err((format!("Invalid {name}"), name)),
            },
        }
    };

    let expected_sync_sequence = match parse_int("syncSeq", None, 0, i64::MAX) {
        Ok(value) => value,
        Err((msg, field)) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &msg,
                Some(field),
                request_id,
            );
        }
    };
    let offset = match parse_int("offset", Some(0), 0, i64::MAX) {
        Ok(value) => value,
        Err((msg, field)) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &msg,
                Some(field),
                request_id,
            );
        }
    };
    let limit = match parse_int("limit", Some(50), 1, 100) {
        Ok(value) => value,
        Err((msg, field)) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &msg,
                Some(field),
                request_id,
            );
        }
    };

    let mut sequence = expected_sync_sequence;
    let mut stored = Value::Null;
    for _ in 0..STREAMING_HEAD_READ_ATTEMPTS {
        let mut payload = Map::new();
        payload.insert(
            "conversation_id".to_owned(),
            Value::String(conv_id.to_owned()),
        );
        payload.insert("user_id".to_owned(), Value::from(user_id));
        payload.insert("lane_id".to_owned(), Value::String(lane.clone()));
        payload.insert("sync_sequence".to_owned(), Value::from(sequence));
        payload.insert("offset".to_owned(), Value::from(offset));
        payload.insert("limit".to_owned(), Value::from(limit));
        payload.insert("anchor_turn_id".to_owned(), Value::String(anchor.clone()));
        let answer = match routes.query("turn.sync.round_directory", payload).await {
            Ok(value) => value,
            Err(error) => {
                return native_storage_error_response(
                    method,
                    &error,
                    "conversation.sync.round_directory",
                    request_id,
                );
            }
        };
        if answer.is_null() {
            return native_error_response(
                method,
                StatusCode::NOT_FOUND,
                "Conversation not found",
                None,
                request_id,
            );
        }
        let head = answer.get("syncSeq").and_then(Value::as_i64).unwrap_or(0);
        let stale = answer.get("stale").and_then(Value::as_bool) == Some(true);
        stored = answer;
        if !stale || head < expected_sync_sequence {
            break;
        }
        sequence = head;
    }

    // Match `lib/api_response.py:api_prevalidated_payload` -> `_passthrough_body`:
    // storage returns the round-directory object without `ok`, and the HTTP
    // boundary defaults `ok: true` for 2xx responses.
    if let Some(obj) = stored.as_object_mut() {
        obj.entry("ok".to_owned()).or_insert(Value::Bool(true));
    }
    let bytes = serde_json::to_vec(&stored).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(method, StatusCode::OK, bytes, None, &[])
}

// ── Turn read adapters (mirrors lib/conversation_sync/service.py +
//    lib/turn_projection_segments.py for modern normalized & simple turns) ──

fn adapt_turn_read(turn: &mut Value) {
    let Some(turn_obj) = turn.as_object_mut() else {
        return;
    };
    let Some(projection) = turn_obj
        .get_mut("projection")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    // 1. `_backfill_legacy_observation_attempt_ids`
    if let Some(observations) = projection
        .get_mut("timingTrace")
        .and_then(Value::as_object_mut)
        .and_then(|trace| trace.get_mut("clientObservations"))
        .and_then(Value::as_array_mut)
    {
        for item in observations.iter_mut() {
            if let Some(obs) = item.as_object_mut() {
                obs.entry("attemptId".to_owned())
                    .or_insert_with(|| Value::String(String::new()));
            }
        }
    }
    // 2. `_drop_legacy_last_round_usage_attribution`
    if let Some(last_round) = projection
        .get_mut("lastRoundUsage")
        .and_then(Value::as_object_mut)
    {
        for key in LEGACY_LAST_ROUND_USAGE_FIELDS {
            last_round.remove(key);
        }
    }
}

/// Normalize one Turn for public read (`public_turn_with_stable_segments`).
///
/// Returns `true` when normalized cleanly in Rust with exact parity to
/// `lib/turn_projection_segments.py`, or `false` when a legacy archived Turn
/// requires Python's historical backfill/re-assembly (in which case the router
/// returns `None` and proxies transparently to Python).
fn normalize_public_turn(turn: &mut Value) -> bool {
    let Some(turn_obj) = turn.as_object_mut() else {
        return true;
    };
    let status = turn_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed")
        .to_owned();
    // Pending / running turns are never mutated on read (they are live patch bases).
    if matches!(status.as_str(), "pending" | "running") {
        return true;
    }
    let actor = turn_obj
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("assistant")
        .to_owned();
    let Some(projection) = turn_obj
        .get_mut("projection")
        .and_then(Value::as_object_mut)
    else {
        return true;
    };

    // Refuse legacy overlay keys outside PUBLIC_PROJECTION_FIELDS so Python's
    // `normalize_projection_document` owns historical field lifting.
    if projection
        .keys()
        .any(|key| !PUBLIC_PROJECTION_FIELDS.contains(&key.as_str()))
    {
        return false;
    }
    // Complex normalized sub-documents handled by Python's projection_patch:
    if projection.contains_key("proposedPlan")
        || projection.contains_key("planExecution")
        || projection.contains_key("activityTimeline")
        || projection.contains_key("rolledBack")
    {
        return false;
    }

    // Reserve sidecar block IDs (mirroring `_normalize_sidecar_blocks`).
    let mut reserved_ids: BTreeSet<String> = BTreeSet::new();
    for (field, fallback) in SIDECAR_BLOCK_FIELDS {
        if let Some(sidecar) = projection.get_mut(*field).and_then(Value::as_object_mut) {
            let block_id = sidecar
                .get("blockId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(fallback)
                .to_owned();
            sidecar.insert("blockId".to_owned(), Value::String(block_id.clone()));
            reserved_ids.insert(block_id);
        }
    }
    if ATTACHMENT_SIDECAR_FIELDS.iter().any(|field| {
        projection.get(*field).is_some_and(|value| match value {
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
            Value::String(text) => !text.is_empty(),
            Value::Bool(flag) => *flag,
            Value::Number(_) => true,
            Value::Null => false,
        })
    }) {
        reserved_ids.insert("attachments".to_owned());
    }
    if let Some(provenance) = projection.get("provenance").and_then(Value::as_object) {
        if provenance.contains_key("blockId") {
            let block_id = provenance
                .get("blockId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("provenance");
            reserved_ids.insert(block_id.to_owned());
        }
    }
    for (field, channel) in INJECTION_LANE_FIELDS {
        if let Some(Value::Array(records)) = projection.get_mut(*field) {
            let mut claimed: BTreeMap<String, usize> = BTreeMap::new();
            for item in records.iter_mut() {
                let Some(record) = item.as_object_mut() else {
                    continue;
                };
                let declared = record
                    .get("blockId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                let preferred = declared.unwrap_or_else(|| {
                    let round_token = record
                        .get("round")
                        .and_then(Value::as_i64)
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "unknown".to_owned());
                    format!("injection:{channel}:round-{round_token}")
                });
                let count = claimed.entry(preferred.clone()).or_insert(0);
                *count += 1;
                let block_id = if *count == 1 {
                    preferred
                } else {
                    format!("{preferred}~{count}")
                };
                record.insert("blockId".to_owned(), Value::String(block_id.clone()));
                reserved_ids.insert(block_id);
            }
        }
    }

    let tool_rounds = projection
        .get("toolRounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // If any toolRound carries L1/_persistCompacted compaction, let Python
    // synchronize the compacted tool segment mirrors.
    if tool_rounds.iter().any(|round| {
        round.as_object().is_some_and(|obj| {
            obj.get("compactionLayer").and_then(Value::as_str) == Some("L1")
                || obj.get("_persistCompacted").and_then(Value::as_bool) == Some(true)
        })
    }) {
        return false;
    }

    let content = projection
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let thinking = projection
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let mut segments: Vec<Map<String, Value>> = match projection.get("segments") {
        Some(Value::Array(items)) => {
            let mut valid = Vec::with_capacity(items.len());
            let mut covered_tool_ids: BTreeMap<String, usize> = BTreeMap::new();
            for item in items {
                let Some(obj) = item.as_object() else {
                    return false;
                };
                let Some(seg_type) = obj.get("type").and_then(Value::as_str) else {
                    return false;
                };
                match seg_type {
                    "text" | "thinking" => {
                        if !obj.get("text").is_some_and(Value::is_string) {
                            return false;
                        }
                        valid.push(obj.clone());
                    }
                    "system_note" => {
                        // System-note normalization has noteKind/action tables;
                        // fall through to Python when present.
                        return false;
                    }
                    "tool_use" => {
                        let Some(result) = obj.get("result").and_then(Value::as_object) else {
                            return false;
                        };
                        let mut seg = obj.clone();
                        if result.get("status").is_some_and(|value| !value.is_string()) {
                            let mut cleaned_result = result.clone();
                            cleaned_result.remove("status");
                            seg.insert("result".to_owned(), Value::Object(cleaned_result));
                        }
                        if let Some(call_id) = seg
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        {
                            *covered_tool_ids.entry(call_id.to_owned()).or_insert(0) += 1;
                        }
                        valid.push(seg);
                    }
                    _ => return false,
                }
            }
            // Check `_segments_missing_tool_round`: if any real tool round is
            // absent from segments, let Python re-assemble.
            let mut seen_rounds: BTreeMap<String, usize> = BTreeMap::new();
            for round in &tool_rounds {
                let Some(obj) = round.as_object() else {
                    continue;
                };
                if obj.get("syntheticInbox").and_then(Value::as_bool) == Some(true)
                    || obj.get("toolName").and_then(Value::as_str) == Some("_inbox")
                {
                    continue;
                }
                let call_id = obj
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if call_id.is_empty() {
                    continue;
                }
                let occ = seen_rounds.entry(call_id.to_owned()).or_insert(0);
                *occ += 1;
                if *occ > covered_tool_ids.get(call_id).copied().unwrap_or(0) {
                    return false;
                }
            }
            valid
        }
        None => {
            if !tool_rounds.is_empty() {
                // Needs `assemble_segments` for toolRounds -> proxy to Python.
                return false;
            }
            Vec::new()
        }
        Some(_) => return false,
    };

    // `_synchronize_terminal_blocks`
    let terminal_text_index = segments.iter().rposition(|seg| {
        seg.get("type").and_then(Value::as_str) == Some("text")
            && (seg.get("terminal").and_then(Value::as_bool) == Some(true)
                || seg.get("deliverable").and_then(Value::as_bool) == Some(true))
    });
    let resumable = matches!(status.as_str(), "interrupted" | "truncated");
    let terminal_text_index = match terminal_text_index {
        Some(index) => {
            let seg = &mut segments[index];
            seg.insert("text".to_owned(), Value::String(content.clone()));
            seg.insert("deliverable".to_owned(), Value::Bool(true));
            seg.insert("terminal".to_owned(), Value::Bool(true));
            if resumable {
                seg.insert("resumable".to_owned(), Value::Bool(true));
            } else {
                seg.remove("resumable");
            }
            Some(index)
        }
        None if !content.is_empty() || actor != "human" => {
            let mut seg = Map::new();
            seg.insert("type".to_owned(), Value::String("text".to_owned()));
            seg.insert(
                "blockId".to_owned(),
                Value::String("text:terminal".to_owned()),
            );
            seg.insert("text".to_owned(), Value::String(content.clone()));
            seg.insert("deliverable".to_owned(), Value::Bool(true));
            seg.insert("terminal".to_owned(), Value::Bool(true));
            if resumable {
                seg.insert("resumable".to_owned(), Value::Bool(true));
            }
            segments.push(seg);
            Some(segments.len() - 1)
        }
        None => None,
    };

    let terminal_thinking_index = segments.iter().rposition(|seg| {
        seg.get("type").and_then(Value::as_str) == Some("thinking")
            && seg.get("terminal").and_then(Value::as_bool) == Some(true)
    });
    if let Some(index) = terminal_thinking_index {
        segments[index].insert("text".to_owned(), Value::String(thinking));
    } else if !thinking.is_empty() {
        let mut seg = Map::new();
        seg.insert("type".to_owned(), Value::String("thinking".to_owned()));
        seg.insert(
            "blockId".to_owned(),
            Value::String("thinking:terminal".to_owned()),
        );
        seg.insert("text".to_owned(), Value::String(thinking));
        seg.insert("deliverable".to_owned(), Value::Bool(false));
        seg.insert("terminal".to_owned(), Value::Bool(true));
        match terminal_text_index {
            Some(text_index) => segments.insert(text_index, seg),
            None => segments.push(seg),
        }
    }

    // `_stable_block_ids`
    let mut claimed: BTreeMap<String, usize> = reserved_ids.into_iter().map(|id| (id, 1)).collect();
    let mut normalized_segments = Vec::with_capacity(segments.len());
    for (position, mut seg) in segments.into_iter().enumerate() {
        let preferred = seg
            .get("blockId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fallback_block_id(&seg, position));
        let count = claimed.entry(preferred.clone()).or_insert(0);
        *count += 1;
        let block_id = if *count == 1 {
            preferred
        } else {
            format!("{preferred}~{count}")
        };
        seg.insert("blockId".to_owned(), Value::String(block_id));
        seg.remove("_round");
        normalized_segments.push(Value::Object(seg));
    }
    projection.insert("segments".to_owned(), Value::Array(normalized_segments));
    true
}

fn fallback_block_id(segment: &Map<String, Value>, position: usize) -> String {
    let seg_type = segment
        .get("type")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("text");
    if seg_type == "tool_use" {
        if let Some(call_id) = segment
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return format!("tool:{call_id}");
        }
    }
    if segment.get("terminal").and_then(Value::as_bool) == Some(true) {
        return format!("{seg_type}:terminal");
    }
    if let Some(llm_round) = segment.get("llmRound").and_then(Value::as_i64) {
        let scope = segment
            .get("attemptId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                segment
                    .get("taskId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            });
        let prefix = scope.map(|s| format!("attempt-{s}:")).unwrap_or_default();
        return format!("{seg_type}:{prefix}llm-{llm_round}");
    }
    format!("{seg_type}:legacy-{position}")
}

// ── GET /api/v4/conversations/{conversationId}/turns/{turnId} ─────────

async fn handle_turn_read(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(user_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        ));
    };
    if conv_id.is_empty()
        || conv_id.chars().count() > 256
        || turn_id.is_empty()
        || turn_id.chars().count() > 128
    {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid conversation Turn identity",
            None,
            request_id,
        ));
    }

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));

    let mut stored = match routes.query("turn.get", payload).await {
        Ok(value) => value,
        Err(error) => {
            return Some(native_storage_error_response(
                method,
                &error,
                "conversation.sync.turn_read",
                request_id,
            ));
        }
    };
    if stored.is_null() {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn not found",
            None,
            request_id,
        ));
    }
    let Some(obj) = stored.as_object_mut() else {
        return Some(native_storage_error_response(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "Invalid conversation Turn result",
                false,
                None,
                Some("turn.get".to_owned()),
            ),
            "conversation.sync.turn_read",
            request_id,
        ));
    };
    if !obj
        .get("presentationId")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
    {
        let fallback_id = obj
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        obj.insert("presentationId".to_owned(), Value::String(fallback_id));
    }
    adapt_turn_read(&mut stored);
    if !normalize_public_turn(&mut stored) {
        // Legacy archived Turn requiring Python backfill; fall through to proxy.
        return None;
    }

    let turn_json = serde_json::to_string(&stored).unwrap_or_else(|_| "{}".to_owned());
    let body = format!(
        "{{\"ok\":true,\"contract\":\"tofu.conversation-sync.turn-read/v1\",\"turn\":{turn_json}}}"
    )
    .into_bytes();
    Some(json_bytes_response(
        method,
        StatusCode::OK,
        body,
        Some("private, no-store"),
        &[],
    ))
}

// ── GET /api/v4/conversations/{conversationId}/turns/history ──────────

fn stale_turn_page_response(
    method: &Method,
    current_sync_seq: Option<i64>,
    reason: Option<&str>,
    request_id: &str,
) -> Response<BoxBody> {
    let mut body = Map::new();
    if let Some(seq) = current_sync_seq {
        body.insert("currentSyncSeq".to_owned(), Value::from(seq));
    } else if let Some(reason) = reason {
        body.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    body.insert(
        "error".to_owned(),
        Value::String("history_page_stale".to_owned()),
    );
    body.insert("ok".to_owned(), Value::Bool(false));
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[])
}

async fn handle_turn_history_page(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(user_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        ));
    };
    let params = parse_query_multi(query);

    let segment_values = params.get("segmentPayload");
    let segment_payload = match segment_values.map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([single]) if single == "full" || single == "refs" => single.as_str(),
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation segment payload",
                Some("segmentPayload"),
                request_id,
            ));
        }
    };
    let tool_payload = match params.get("toolPayload").map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([single]) if single == "full" || (single == "lazy" && segment_payload == "refs") => {
            single.as_str()
        }
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation tool payload",
                Some("toolPayload"),
                request_id,
            ));
        }
    };
    let provider_replay = match params.get("providerReplayPayload").map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([single]) if single == "full" || (single == "none" && segment_payload == "refs") => {
            single.as_str()
        }
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation provider replay payload",
                Some("providerReplayPayload"),
                request_id,
            ));
        }
    };

    let lane_id = match params.get("laneId").map(Vec::as_slice) {
        Some([single]) => {
            if single.is_empty() || single != single.trim() || single.chars().count() > 128 {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history laneId",
                    Some("laneId"),
                    request_id,
                ));
            }
            single.clone()
        }
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "A conversation history laneId is required",
                Some("laneId"),
                request_id,
            ));
        }
    };

    let sync_sequence = match params.get("syncSeq").map(Vec::as_slice) {
        Some([single]) => match single.parse::<i64>() {
            Ok(value) if value >= 0 => value,
            _ => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history syncSeq",
                    Some("syncSeq"),
                    request_id,
                ));
            }
        },
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "A conversation history syncSeq is required",
                Some("syncSeq"),
                request_id,
            ));
        }
    };

    let before_ordinal = match params.get("beforeOrdinal").map(Vec::as_slice) {
        None | Some([]) => None,
        Some([single]) => match single.parse::<i64>() {
            Ok(value) if value >= 0 => Some(value),
            _ => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history beforeOrdinal",
                    Some("beforeOrdinal"),
                    request_id,
                ));
            }
        },
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation history beforeOrdinal",
                Some("beforeOrdinal"),
                request_id,
            ));
        }
    };

    let mut limit = match params.get("limit").map(Vec::as_slice) {
        None | Some([]) => 64,
        Some([single]) => match single.parse::<i64>() {
            Ok(value) if (1..=MAX_TURN_HISTORY_PAGE).contains(&value) => value,
            _ => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history limit",
                    Some("limit"),
                    request_id,
                ));
            }
        },
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation history limit",
                Some("limit"),
                request_id,
            ));
        }
    };

    let max_projection_bytes = match params.get("windowBytes").map(Vec::as_slice) {
        None | Some([]) => 0,
        Some([single]) => {
            let digits_only = !single.is_empty() && single.bytes().all(|b| b.is_ascii_digit());
            match single.parse::<i64>() {
                Ok(value)
                    if digits_only && (WINDOW_BYTES_MIN..=WINDOW_BYTES_MAX).contains(&value) =>
                {
                    value
                }
                _ => {
                    return Some(native_error_response(
                        method,
                        StatusCode::BAD_REQUEST,
                        "Invalid conversation windowBytes",
                        Some("windowBytes"),
                        request_id,
                    ));
                }
            }
        }
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation windowBytes",
                Some("windowBytes"),
                request_id,
            ));
        }
    };

    let position: Option<ReplayPosition> = match params.get("cursor").map(Vec::as_slice) {
        None | Some([]) => None,
        Some([single]) => match decode_cursor(conv_id, user_id, Some(single.as_str())) {
            Ok(pos) => {
                if pos.sequence != sync_sequence {
                    return Some(native_error_response(
                        method,
                        StatusCode::BAD_REQUEST,
                        "The conversation history cursor must name syncSeq",
                        Some("cursor"),
                        request_id,
                    ));
                }
                Some(pos)
            }
            Err(_) => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history cursor",
                    Some("cursor"),
                    request_id,
                ));
            }
        },
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation history cursor",
                Some("cursor"),
                request_id,
            ));
        }
    };

    let mut sequence = sync_sequence;
    let mut stored_doc: Option<Map<String, Value>> = None;
    for _ in 0..STREAMING_HEAD_READ_ATTEMPTS {
        let answer = loop {
            let mut payload = Map::new();
            payload.insert(
                "conversation_id".to_owned(),
                Value::String(conv_id.to_owned()),
            );
            payload.insert("user_id".to_owned(), Value::from(user_id));
            payload.insert("lane_id".to_owned(), Value::String(lane_id.clone()));
            payload.insert("sync_sequence".to_owned(), Value::from(sequence));
            payload.insert("limit".to_owned(), Value::from(limit));
            if let Some(before_ordinal) = before_ordinal {
                payload.insert("before_ordinal".to_owned(), Value::from(before_ordinal));
            }
            if max_projection_bytes > 0 {
                payload.insert(
                    "max_projection_bytes".to_owned(),
                    Value::from(max_projection_bytes),
                );
            }
            if let Some(pos) = position.as_ref().filter(|pos| pos.sequence > 0) {
                payload.insert("anchor_sequence".to_owned(), Value::from(pos.sequence));
            }
            match routes.query("turn.sync.page", payload).await {
                Ok(value) => break value,
                Err(error) if error.is_resource_bound_refusal() && limit > 1 => {
                    limit = (limit / 2).max(1);
                    continue;
                }
                Err(error) => {
                    return Some(native_storage_error_response(
                        method,
                        &error,
                        "conversation.sync.turn_page",
                        request_id,
                    ));
                }
            }
        };
        if answer.is_null() {
            return Some(native_error_response(
                method,
                StatusCode::NOT_FOUND,
                "Conversation not found",
                None,
                request_id,
            ));
        }
        let Some(obj) = answer.as_object() else {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "Invalid conversation sync turn page result",
                    false,
                    None,
                    Some("turn.sync.page".to_owned()),
                ),
                "conversation.sync.turn_page",
                request_id,
            ));
        };
        if obj.get("stale").and_then(Value::as_bool) != Some(true) {
            stored_doc = Some(obj.clone());
            break;
        }
        let head = obj.get("syncSequence").and_then(Value::as_i64).unwrap_or(0);
        if head < sync_sequence {
            if position.is_some() {
                return Some(stale_turn_page_response(
                    method,
                    None,
                    Some("cursor_invalid"),
                    request_id,
                ));
            }
            return Some(stale_turn_page_response(
                method,
                Some(head),
                None,
                request_id,
            ));
        }
        sequence = head;
    }

    let Some(stored) = stored_doc else {
        return Some(stale_turn_page_response(
            method,
            Some(sequence),
            None,
            request_id,
        ));
    };

    let page_seq = stored
        .get("syncSequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let epoch = match stored.get("authorityEpoch").and_then(Value::as_str) {
        Some(value) if is_lineage_value(value) => value.to_owned(),
        _ => {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "turn.sync.page result carries no replay lineage",
                    false,
                    None,
                    Some("turn.sync.page".to_owned()),
                ),
                "conversation.sync.turn_page",
                request_id,
            ));
        }
    };
    let head_digest = match stored.get("headDigest") {
        Some(Value::Null) => String::new(),
        Some(Value::String(value)) if is_lineage_value(value) => value.clone(),
        _ => {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "turn.sync.page result carries no replay lineage",
                    false,
                    None,
                    Some("turn.sync.page".to_owned()),
                ),
                "conversation.sync.turn_page",
                request_id,
            ));
        }
    };

    if let Some(pos) = position.as_ref() {
        let reset_reason = if pos.sequence > 0 && pos.epoch.is_empty() {
            Some("cursor_without_lineage")
        } else if stored.get("resetRequired").and_then(Value::as_bool) == Some(true) {
            Some(
                stored
                    .get("resetReason")
                    .and_then(Value::as_str)
                    .unwrap_or("cursor_invalid"),
            )
        } else if pos.sequence == 0 {
            None
        } else {
            match stored.get("anchorDigest") {
                Some(Value::Null) => {
                    if pos.epoch == epoch {
                        None
                    } else {
                        Some("cursor_lineage_unproven")
                    }
                }
                Some(Value::String(anchor)) if is_lineage_value(anchor) => {
                    if anchor == &pos.digest {
                        None
                    } else {
                        Some("cursor_change_replaced")
                    }
                }
                _ => {
                    return Some(native_storage_error_response(
                        method,
                        &RouteStorageError::new(
                            "database_protocol_error",
                            "turn.sync.page result does not name the cursor's change",
                            false,
                            None,
                            Some("turn.sync.page".to_owned()),
                        ),
                        "conversation.sync.turn_page",
                        request_id,
                    ));
                }
            }
        };
        if let Some(reason) = reset_reason {
            return Some(stale_turn_page_response(
                method,
                None,
                Some(reason),
                request_id,
            ));
        }
    }

    let cursor = match encode_cursor(
        conv_id,
        user_id,
        &ReplayPosition {
            sequence: page_seq,
            epoch,
            digest: head_digest,
        },
    ) {
        Ok(cursor) => cursor,
        Err(_) => {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "turn.sync.page result carries no replay lineage",
                    false,
                    None,
                    Some("turn.sync.page".to_owned()),
                ),
                "conversation.sync.turn_page",
                request_id,
            ));
        }
    };

    let mut turns = stored
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for turn in &mut turns {
        adapt_turn_read(turn);
        if !normalize_public_turn(turn) && !snapshot_projection::normalize_legacy(turn) {
            return None;
        }
    }
    let attempts = stored
        .get("attempts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let conversation_revision = stored
        .get("conversationRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let out_lane_id = stored
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(&lane_id);
    let out_before_ordinal = stored
        .get("beforeOrdinal")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let next_before_ordinal = stored
        .get("nextBeforeOrdinal")
        .cloned()
        .unwrap_or(Value::Null);
    let has_more = stored
        .get("hasMore")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let total_turns = stored
        .get("totalTurns")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut page = json!({
        "ok": true,
        "contract": "tofu.conversation-sync.turn-page/v1",
        "conversationId": conv_id,
        "conversationRevision": conversation_revision,
        "syncSeq": page_seq,
        "cursor": cursor,
        "laneId": out_lane_id,
        "beforeOrdinal": out_before_ordinal,
        "nextBeforeOrdinal": next_before_ordinal,
        "hasMore": has_more,
        "totalTurns": total_turns,
        "turns": turns,
        "attempts": attempts,
    });
    if segment_payload == "refs" {
        snapshot_projection::apply(
            page.as_object_mut().expect("history page object"),
            conv_id,
            &turn_image_owner_scope(user_id, conv_id),
            tool_payload == "lazy",
            provider_replay == "none",
        );
    }
    let body = serde_json::to_vec(&page).unwrap_or_else(|_| b"{}".to_vec());
    Some(json_bytes_response(method, StatusCode::OK, body, None, &[]))
}

// ── Conversation preview, message activity, compaction archives ───────

fn strip_notranslate_tags(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rem = &input[i..];
            let matched_len = ["<notranslate>", "</notranslate>", "<nt>", "</nt>"]
                .iter()
                .find(|tag| {
                    rem.len() >= tag.len()
                        && rem.as_bytes()[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
                })
                .map(|tag| tag.len());
            if let Some(len) = matched_len {
                i += len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_system_reminders(input: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + OPEN.len()..];
        if let Some(end) = after_open.find(CLOSE) {
            rest = &after_open[end + CLOSE.len()..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn extract_msg_text(msg: &Map<String, Value>) -> String {
    let mut content = msg.get("content");
    if let Some(Value::String(orig)) = msg.get("originalContent") {
        if !orig.trim().is_empty() {
            content = msg.get("originalContent");
        }
    }
    let raw = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let mut parts: Vec<String> = Vec::new();
            for block in blocks {
                match block {
                    Value::String(s) => {
                        if !s.is_empty() {
                            parts.push(s.clone());
                        }
                    }
                    Value::Object(obj) => {
                        let ok_type = match obj.get("type") {
                            None | Some(Value::Null) => true,
                            Some(Value::String(t)) => t == "text" || t == "output_text",
                            _ => false,
                        };
                        if ok_type {
                            if let Some(Value::String(text)) = obj.get("text") {
                                if !text.is_empty() {
                                    parts.push(text.clone());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        _ => return String::new(),
    };
    let no_nt = strip_notranslate_tags(&raw);
    let cleaned = strip_system_reminders(&no_nt);
    cleaned.trim().to_owned()
}

fn first_user_text(messages: &[Value], max_chars: usize) -> String {
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = extract_msg_text(obj);
        if !text.is_empty() {
            if text.chars().count() > max_chars {
                let mut truncated: String = text.chars().take(max_chars).collect();
                truncated.push('\u{2026}');
                return truncated;
            }
            return text;
        }
    }
    String::new()
}

fn py_truthy_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(o)) if o.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_conversation_preview(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let document = match get_document(routes, conv_id, owner_id, 0, None).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let full = project_full_document(&document);
    let messages = full
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let data = json!({
        "id": full.get("id").cloned().unwrap_or_else(|| Value::String(String::new())),
        "title": full.get("title").cloned().unwrap_or_else(|| Value::String(String::new())),
        "firstUserMessage": first_user_text(messages, PREVIEW_MAX_CHARS),
        "msgCount": messages.len(),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_message_activity(
    routes: &NativeRoutes,
    conv_id: &str,
    msg_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let document = match get_document(routes, conv_id, owner_id, 0, None).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let messages = document
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut matches: Vec<(usize, &Map<String, Value>)> = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        if let Some(obj) = msg.as_object() {
            if obj.get("_msgId").and_then(Value::as_str) == Some(msg_id) {
                matches.push((idx, obj));
            }
        }
    }
    if matches.is_empty() {
        return v4_not_found(method, "Message not found", path, request_id);
    }
    if matches.len() != 1 {
        return v4_conflict(method, "duplicate_message_id", path, request_id);
    }
    let (idx, message) = matches[0];
    let mut activity = Map::new();
    for field in MESSAGE_ACTIVITY_FIELDS {
        if let Some(val) = message.get(*field) {
            activity.insert((*field).to_owned(), val.clone());
        }
    }
    let data = json!({
        "msgId": msg_id,
        "idx": idx,
        "activity": Value::Object(activity),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_list_compactions(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("archive_scope".to_owned(), Value::String(String::new()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "limit".to_owned(),
        Value::from(COMPACTION_ARCHIVE_LIST_LIMIT),
    );
    let result = match routes.query("compaction_archive.list", payload).await {
        Ok(val) => val,
        Err(error) if error.code == "database_not_found" => {
            return v4_not_found(method, "Conversation not found", path, request_id);
        }
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let rows = result
        .as_object()
        .and_then(|obj| obj.get("archives"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let count = rows.len();
    let data = json!({
        "compactions": rows,
        "count": count,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_get_compaction(
    routes: &NativeRoutes,
    conv_id: &str,
    archive_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let params = parse_query_multi(query);
    let include_arg = query_first(&params, "includeMessages")
        .unwrap_or("true")
        .to_ascii_lowercase();
    if !matches!(include_arg.as_str(), "true" | "false" | "1" | "0") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_include_messages",
            "invalid_include_messages",
            path,
            request_id,
        ));
    }
    let mut include_messages = matches!(include_arg.as_str(), "true" | "1");
    let view = query_first(&params, "view")
        .unwrap_or("pre")
        .to_ascii_lowercase();
    if !matches!(view.as_str(), "pre" | "post") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_view",
            "invalid_view",
            path,
            request_id,
        ));
    }
    let include_post_messages = view == "post";
    if include_post_messages {
        include_messages = false;
    }
    let download = matches!(
        query_first(&params, "download")
            .unwrap_or("false")
            .to_ascii_lowercase()
            .as_str(),
        "true" | "1"
    );
    if download && !include_post_messages {
        include_messages = true;
    }

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("archive_scope".to_owned(), Value::String(String::new()));
    payload.insert(
        "archive_id".to_owned(),
        Value::String(archive_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("include_messages".to_owned(), Value::Bool(include_messages));
    payload.insert(
        "include_post_messages".to_owned(),
        Value::Bool(include_post_messages),
    );
    let result = match routes.query("compaction_archive.get", payload).await {
        Ok(Value::Null) => {
            return Some(v4_not_found(method, "Archive not found", path, request_id))
        }
        Ok(Value::Object(doc)) => doc,
        Ok(_) => return Some(v4_not_found(method, "Archive not found", path, request_id)),
        Err(error) if error.code == "database_not_found" => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, true)),
    };
    let mut document = result;
    if include_post_messages {
        document.insert("view".to_owned(), Value::String("post".to_owned()));
        let captured = document.get("postMessages").is_some_and(Value::is_array);
        if !captured {
            document.insert("postMessages".to_owned(), Value::Null);
        }
        document.insert(
            "postSnapshot".to_owned(),
            json!({
                "stage": "compaction_result",
                "status": if captured { "captured" } else { "unavailable" },
                "includesRuntimeRecomposition": false,
                "includesProviderAdaptation": false,
            }),
        );
    }
    if download {
        let serialized =
            tokio::task::spawn_blocking(move || serde_json::to_vec(&Value::Object(document))).await;
        let Ok(Ok(bytes)) = serialized else {
            return Some(crate::routes::v4_internal_error(
                method,
                "Could not encode compaction archive",
                path,
                request_id,
            ));
        };
        let safe_archive: String = archive_id
            .chars()
            .take(64)
            .filter(|character| character.is_alphanumeric() || matches!(character, '-' | '_'))
            .collect();
        let archive_name = if safe_archive.is_empty() {
            "snapshot"
        } else {
            &safe_archive
        };
        let suffix = if include_post_messages { "-post" } else { "" };
        let filename = format!("attachment; filename=\"compaction-{archive_name}{suffix}.json\"");
        let Ok(disposition) = HeaderValue::from_bytes(filename.as_bytes()) else {
            return Some(crate::routes::v4_internal_error(
                method,
                "Could not name compaction attachment",
                path,
                request_id,
            ));
        };
        return Some(json_bytes_response(
            method,
            StatusCode::OK,
            bytes,
            Some("private, no-store"),
            &[
                (http::header::CONTENT_DISPOSITION, disposition),
                (
                    http::header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                ),
            ],
        ));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(document),
        request_id,
    ))
}

// ── Conversation metadata, settings, delete, restore, clone mutations ─

#[allow(clippy::too_many_arguments)]
async fn handle_rename_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["title"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_title = py_truthy_str(parsed.get("title"));
    let trimmed = raw_title.trim();
    if trimmed.is_empty() {
        return v4_bad_request(method, "title is empty", path, request_id);
    }
    let title: String = trimmed
        .chars()
        .take(TITLE_MAX_CHARS)
        .collect::<String>()
        .trim_end()
        .to_owned();
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), json!({"title": title}));
    let cmd_id = http_idempotency_command_id(
        "conversation.metadata.update",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.metadata.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let applied = result.as_object().is_some_and(|obj| {
        obj.get("applied").and_then(Value::as_bool) == Some(true)
            && obj.get("missing").and_then(Value::as_bool) != Some(true)
    });
    if !applied {
        return v4_not_found(method, "Conversation not found", path, request_id);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    v4_json_response(method, StatusCode::OK, &json!({"title": title}), request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_patch_settings(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let updates = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    if updates.is_empty() {
        return v4_bad_request(method, "No settings provided", path, request_id);
    }
    if updates.contains_key("touchUpdatedAt") {
        return v4_bad_request(
            method,
            "Browsing cannot mutate conversation recency",
            path,
            request_id,
        );
    }
    let filtered = public_settings(Some(&Value::Object(updates)), false);
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), filtered);
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_not_found(method, "Conversation not found", path, request_id);
    };
    if obj.get("missing").and_then(Value::as_bool) == Some(true) {
        return v4_not_found(method, "Conversation not found", path, request_id);
    }
    if obj.get("applied").and_then(Value::as_bool) != Some(true) {
        return v4_conflict(method, "conversation_changed", path, request_id);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

async fn conversation_has_active_worker_job(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
) -> bool {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("task_kinds".to_owned(), json!([CONVERSATION_TASK_KIND]));
    let Ok(Value::Array(rows)) = routes.query("worker_job.active.list", payload).await else {
        return false;
    };
    rows.iter().any(|row| {
        let Some(obj) = row.as_object() else {
            return false;
        };
        if let Some(uid) = obj.get("userId").and_then(Value::as_i64) {
            if uid != owner_id {
                return false;
            }
        }
        obj.get("conversationId")
            .or_else(|| obj.get("convId"))
            .and_then(Value::as_str)
            == Some(conv_id)
    })
}

async fn cancel_conversation_device_waits(routes: &NativeRoutes, owner_id: i64, conv_id: &str) {
    let prefix = format!("{owner_id}:");
    let mut after_key = String::new();
    let mut matching_pointers: Vec<(String, i64, String)> = Vec::new();
    loop {
        let mut list_payload = Map::new();
        list_payload.insert(
            "namespace".to_owned(),
            Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
        );
        list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        list_payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        list_payload.insert("limit".to_owned(), Value::from(1000));
        list_payload.insert("user_id".to_owned(), Value::from(owner_id));
        let Ok(Value::Array(rows)) = routes.query("record.list", list_payload).await else {
            return;
        };
        if rows.is_empty() {
            break;
        }
        let mut last_key = String::new();
        for row in &rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let Some(key) = obj.get("key").and_then(Value::as_str) else {
                continue;
            };
            last_key = key.to_owned();
            let version = obj.get("version").and_then(Value::as_i64).unwrap_or(0);
            let Some(val) = obj.get("value").and_then(Value::as_object) else {
                continue;
            };
            if val.get("conversationId").and_then(Value::as_str) == Some(conv_id) {
                if let Some(wait_id) = val.get("waitId").and_then(Value::as_str) {
                    matching_pointers.push((key.to_owned(), version, wait_id.to_owned()));
                }
            }
        }
        if rows.len() < 1000 || last_key.is_empty() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }

    for (pointer_key, pointer_version, wait_id) in matching_pointers {
        let wait_key = format!("{owner_id}:{wait_id}");
        for _ in 0..4 {
            let mut get_payload = Map::new();
            get_payload.insert(
                "namespace".to_owned(),
                Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
            );
            get_payload.insert("key".to_owned(), Value::String(wait_key.clone()));
            get_payload.insert("user_id".to_owned(), Value::from(owner_id));
            match routes.query("record.get", get_payload).await {
                Ok(Value::Null) => {
                    let mut del_payload = Map::new();
                    del_payload.insert(
                        "namespace".to_owned(),
                        Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
                    );
                    del_payload.insert("key".to_owned(), Value::String(pointer_key.clone()));
                    del_payload.insert("expected_version".to_owned(), Value::from(pointer_version));
                    del_payload.insert("user_id".to_owned(), Value::from(owner_id));
                    let cmd_id = random_hex(12).ok().map(|h| format!("device-wait-del:{h}"));
                    let _ = routes.command("record.delete", del_payload, cmd_id).await;
                    break;
                }
                Ok(Value::Object(row)) => {
                    let ver = row.get("version").and_then(Value::as_i64).unwrap_or(0);
                    let Some(mut val) = row.get("value").and_then(Value::as_object).cloned() else {
                        break;
                    };
                    if val.get("state").and_then(Value::as_str) != Some("pending") {
                        break;
                    }
                    val.insert("state".to_owned(), Value::String("cancelled".to_owned()));
                    val.insert("closedAt".to_owned(), Value::from(now_millis()));
                    val.insert(
                        "closeReason".to_owned(),
                        Value::String("conversation_deleted".to_owned()),
                    );
                    val.insert("delivery".to_owned(), Value::Null);
                    let mut put_payload = Map::new();
                    put_payload.insert(
                        "namespace".to_owned(),
                        Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
                    );
                    put_payload.insert("key".to_owned(), Value::String(wait_key.clone()));
                    put_payload.insert("value".to_owned(), Value::Object(val));
                    put_payload.insert("expected_version".to_owned(), Value::from(ver));
                    put_payload.insert("user_id".to_owned(), Value::from(owner_id));
                    let cmd_id = random_hex(12)
                        .ok()
                        .map(|h| format!("device-wait-cancel:{h}"));
                    match routes.command("record.put", put_payload, cmd_id).await {
                        Ok(_) => {
                            let mut del_payload = Map::new();
                            del_payload.insert(
                                "namespace".to_owned(),
                                Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
                            );
                            del_payload
                                .insert("key".to_owned(), Value::String(pointer_key.clone()));
                            del_payload.insert(
                                "expected_version".to_owned(),
                                Value::from(pointer_version),
                            );
                            del_payload.insert("user_id".to_owned(), Value::from(owner_id));
                            let del_cmd =
                                random_hex(12).ok().map(|h| format!("device-wait-del:{h}"));
                            let _ = routes.command("record.delete", del_payload, del_cmd).await;
                            break;
                        }
                        Err(err) if err.code == "database_conflict" => continue,
                        Err(_) => break,
                    }
                }
                _ => break,
            }
        }
    }
}

fn conversation_lifecycle_payload(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
    principal: Option<&AuthContext>,
) -> Map<String, Value> {
    let mut payload = Map::from_iter([
        ("conv_id".to_owned(), Value::from(conv_id)),
        ("user_id".to_owned(), Value::from(owner_id)),
    ]);
    if routes.store.bound_sqlite_owner().is_some() {
        let tenant = super::tenant_id_str(principal);
        if !tenant.is_empty() {
            payload.insert("tenant_id".to_owned(), Value::String(tenant));
        }
    }
    payload
}

#[allow(clippy::too_many_arguments)]
async fn handle_delete_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if conversation_has_active_worker_job(routes, owner_id, conv_id).await {
        // Fall through to Python so `abort_running_tasks_for_conv` cancels the
        // live resident task before deleting the conversation.
        return None;
    }
    let payload = conversation_lifecycle_payload(routes, owner_id, conv_id, principal);
    let cmd_id = http_idempotency_command_id(
        "conversation.delete",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.delete", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, true)),
    };
    let Some(obj) = result.as_object() else {
        return Some(v4_not_found(
            method,
            "Conversation not found",
            path,
            request_id,
        ));
    };
    if obj.get("deleted").and_then(Value::as_bool) != Some(true) {
        return Some(v4_not_found(
            method,
            "Conversation not found",
            path,
            request_id,
        ));
    }
    routes.notify_conv_changed(owner_id, conv_id, None, true);
    cancel_conversation_device_waits(routes, owner_id, conv_id).await;
    let deleted_at = obj.get("deletedAt").cloned().unwrap_or(Value::Null);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "recoverable": true,
            "deletedAt": deleted_at,
        }),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_restore_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let payload = conversation_lifecycle_payload(routes, owner_id, conv_id, principal);
    let cmd_id = http_idempotency_command_id(
        "conversation.restore",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.restore", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_not_found(method, "Deleted conversation not found", path, request_id);
    };
    if obj.get("missing").and_then(Value::as_bool) == Some(true) {
        return v4_not_found(method, "Deleted conversation not found", path, request_id);
    }
    if obj.get("conflict").and_then(Value::as_bool) == Some(true)
        || obj.get("restored").and_then(Value::as_bool) != Some(true)
    {
        return v4_conflict(method, "conversation_id_conflict", path, request_id);
    }
    let rev = int_field(obj, "rev");
    let turn_count = int_field(obj, "turnCount");
    routes.notify_conv_changed(owner_id, conv_id, Some(rev), false);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "restored": true,
            "rev": rev,
            "turnCount": turn_count,
        }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_clone_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conversationId", "title"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let dest_id = py_truthy_str(parsed.get("conversationId"))
        .trim()
        .to_owned();
    if dest_id.is_empty() || dest_id.chars().count() > 256 {
        return v4_bad_request(
            method,
            "A destination conversationId is required",
            path,
            request_id,
        );
    }
    let custom_title = match parsed.get("title") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => {
            return v4_bad_request(method, "title must be a non-empty string", path, request_id);
        }
    };

    let mut payload = conversation_lifecycle_payload(routes, owner_id, conv_id, principal);
    payload.insert(
        "destination_conv_id".to_owned(),
        Value::String(dest_id.clone()),
    );
    if let Some(title) = custom_title {
        payload.insert("title".to_owned(), Value::String(title));
    }
    let cmd_id =
        http_idempotency_command_id("conversation.clone", owner_id, conv_id, headers, request_id);
    let result = match routes
        .command("conversation.clone", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_not_found(method, "Source conversation not found", path, request_id);
    };
    if obj.get("missing").and_then(Value::as_bool) == Some(true) {
        return v4_not_found(method, "Source conversation not found", path, request_id);
    }
    if obj.get("busy").and_then(Value::as_bool) == Some(true) {
        return v4_conflict(method, "conversation_active", path, request_id);
    }
    if obj.get("cloned").and_then(Value::as_bool) != Some(true) {
        return v4_conflict(method, "conversation_clone_failed", path, request_id);
    }
    let turn_count = int_field(obj, "turnCount");
    let archive_count = int_field(obj, "archiveCount");
    routes.notify_conv_changed(owner_id, &dest_id, Some(0), false);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "conversationId": dest_id,
            "turnCount": turn_count,
            "archiveCount": archive_count,
            "rev": 0,
        }),
        request_id,
    )
}

// ── Chat queue read & delete routes (mirrors routes/chat_queue.py) ────

fn project_queue_preview(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .filter_map(|row| {
            let obj = row.as_object()?;
            let mut out = Map::new();
            for key in QUEUE_PREVIEW_KEYS {
                if let Some(val) = obj.get(*key) {
                    out.insert((*key).to_owned(), val.clone());
                }
            }
            Some(Value::Object(out))
        })
        .collect()
}

fn value_is_truthy_str(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::String(s)) if !s.is_empty())
}

#[allow(clippy::too_many_arguments)]
async fn handle_chat_queue_get(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let items = match routes.query("queue.list", payload).await {
        Ok(Value::Array(rows)) => project_queue_preview(&rows),
        Ok(_) => Vec::new(),
        Err(_) => Vec::new(), // Mirrors chat_queue_get degraded empty-list fallback.
    };
    v4_conditional_read_response(method, headers, &json!({"items": items}), request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_chat_queue_remove(
    routes: &NativeRoutes,
    conv_id: &str,
    queue_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut list_payload = Map::new();
    list_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    list_payload.insert("user_id".to_owned(), Value::from(owner_id));
    list_payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let rows = match routes.query("queue.list", list_payload).await {
        Ok(Value::Array(rows)) => rows,
        Ok(_) => Vec::new(),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let matching = rows.iter().find(|row| {
        row.as_object()
            .and_then(|o| o.get("queueId"))
            .and_then(Value::as_str)
            == Some(queue_id)
    });
    let Some(row) = matching else {
        return Some(v4_not_found(method, "Not found", path, request_id));
    };
    if value_is_truthy_str(row.as_object().and_then(|o| o.get("attemptId"))) {
        // Materialized turn pairs need Python's `turn.queue.cancel` path.
        return None;
    }
    let mut cmd_payload = Map::new();
    cmd_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    cmd_payload.insert("queue_id".to_owned(), Value::String(queue_id.to_owned()));
    cmd_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let cmd_id = Some(format!("queue-remove:{conv_id}:{queue_id}"));
    let result = match routes.command("queue.remove", cmd_payload, cmd_id).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let removed = result
        .as_object()
        .and_then(|o| o.get("removed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !removed {
        return Some(v4_not_found(method, "Not found", path, request_id));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_chat_queue_clear(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut list_payload = Map::new();
    list_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    list_payload.insert("user_id".to_owned(), Value::from(owner_id));
    list_payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let rows = match routes.query("queue.list", list_payload).await {
        Ok(Value::Array(rows)) => rows,
        Ok(_) => Vec::new(),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    if rows.is_empty() {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"cleared": 0}),
            request_id,
        ));
    }
    if rows
        .iter()
        .any(|row| value_is_truthy_str(row.as_object().and_then(|o| o.get("attemptId"))))
    {
        return None;
    }
    let queue_ids: Vec<&str> = rows
        .iter()
        .filter_map(|row| {
            row.as_object()
                .and_then(|o| o.get("queueId"))
                .and_then(Value::as_str)
        })
        .collect();
    let mut cmd_payload = Map::new();
    cmd_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    cmd_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let cmd_id = Some(format!("queue-clear:{conv_id}:{}", queue_ids.join(",")));
    let result = match routes.command("queue.clear", cmd_payload, cmd_id).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let cleared = result
        .as_object()
        .map(|o| int_field(o, "cleared"))
        .unwrap_or(0);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"cleared": cleared}),
        request_id,
    ))
}

// ── Wave 4 Conversation & Chat Mutations / Reads ───────────────────────

const SCHEDULED_COMPACTION_NAMESPACE: &str = "conversation.working_view_compaction.v1";

fn sha256_hex_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn delete_receipt_command_id(kind: &str, identities: &[&str]) -> String {
    let joined = identities.join("\0");
    format!("{kind}:{}", sha256_hex_bytes(joined.as_bytes()))
}

pub(super) fn raw_v3_ok(method: &Method, val: &Value) -> Response<BoxBody> {
    let mut owned = val.clone();
    if let Some(obj) = owned.as_object_mut() {
        obj.entry("ok".to_owned()).or_insert(Value::Bool(true));
    }
    let bytes = serde_json::to_vec(&owned).unwrap_or_else(|_| b"{\"ok\":true}".to_vec());
    json_bytes_response(method, StatusCode::OK, bytes, None, &[])
}

pub(super) fn native_turn_command_error(
    method: &Method,
    err: &crate::routes::RouteStorageError,
    operation: &str,
    request_id: &str,
) -> Response<BoxBody> {
    if err.code == "database_not_found" {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            &err.message,
            None,
            request_id,
        );
    }
    if err.code == "database_conflict" {
        let mut body = Map::new();
        body.insert(
            "error".to_owned(),
            json!({"kind": err.code, "message": err.message}),
        );
        body.insert("ok".to_owned(), Value::Bool(false));
        if !request_id.is_empty() {
            body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        return json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[]);
    }
    native_storage_error_response(method, err, operation, request_id)
}

async fn handle_autopilot_report(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let params = parse_query_multi(query);
    let conv_id = query_first(&params, "convId")
        .unwrap_or("")
        .trim()
        .to_owned();
    let run_id = query_first(&params, "runId")
        .unwrap_or("")
        .trim()
        .to_owned();
    if conv_id.is_empty() {
        return v4_bad_request(method, "convId is required", path, request_id);
    }
    if run_id.is_empty() {
        return v4_bad_request(method, "runId is required", path, request_id);
    }
    let tenant_id = crate::routes::tenant_id_str(principal);
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    payload.insert("run_id".to_owned(), Value::String(run_id));

    let raw = match routes.query("goal.run.get", payload).await {
        Ok(v) => v,
        Err(_) => {
            return crate::routes::v4_service_unavailable(
                method,
                "report_unavailable",
                path,
                request_id,
            );
        }
    };
    let Some(obj) = raw.as_object() else {
        return v4_not_found(method, "goal_run_report", path, request_id);
    };
    let got_run = obj.get("runId").and_then(Value::as_str).unwrap_or("");
    let got_conv = obj
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if got_run.is_empty() || got_conv != conv_id {
        return v4_not_found(method, "goal_run_report", path, request_id);
    }
    let report = obj.get("stopReport").and_then(Value::as_str).unwrap_or("");
    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "runId": got_run,
            "report": report,
        }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_chat_tool_state(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let updates = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    if updates.is_empty() {
        return v4_bad_request(method, "No settings provided", path, request_id);
    }
    let filtered = public_settings(Some(&Value::Object(updates)), false);
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), filtered);
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let missing = result
        .as_object()
        .is_none_or(|obj| obj.get("missing").and_then(Value::as_bool) == Some(true));
    if missing {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({"skipped": true}),
            request_id,
        );
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

fn classify_branch_kind(title: &str) -> &'static str {
    let lower = title.to_lowercase();
    if lower.contains("paper") || lower.contains("论文") || lower.contains("arxiv") {
        "paper"
    } else if lower.contains("code")
        || lower.contains("代码")
        || lower.contains("实现")
        || lower.contains("implement")
    {
        "code"
    } else if lower.contains("data") || lower.contains("数据") || lower.contains("dataset") {
        "data"
    } else if lower.contains("math")
        || lower.contains("公式")
        || lower.contains("proof")
        || lower.contains("证明")
    {
        "math"
    } else if lower.contains("image")
        || lower.contains("图")
        || lower.contains("visual")
        || lower.contains("vision")
    {
        "image"
    } else if lower.contains("compare") || lower.contains("对比") || lower.contains("vs") {
        "compare"
    } else if lower.contains("bug")
        || lower.contains("error")
        || lower.contains("issue")
        || lower.contains("问题")
    {
        "bug"
    } else if lower.contains("todo") || lower.contains("plan") || lower.contains("计划") {
        "todo"
    } else if lower.contains("idea") || lower.contains("想法") || lower.contains("thought") {
        "idea"
    } else if lower.contains("summary") || lower.contains("总结") || lower.contains("概述") {
        "summary"
    } else {
        "generic"
    }
}

fn handle_classify_branch(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["title"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(raw_title) = parsed.get("title") else {
        return v4_bad_request(method, "title is required", path, request_id);
    };
    let Some(title) = raw_title.as_str() else {
        return v4_bad_request(method, "title must be a string", path, request_id);
    };
    let trimmed = title.trim();
    if trimmed.chars().count() > 200 {
        return v4_bad_request(method, "title exceeds 200 characters", path, request_id);
    }
    let kind = classify_branch_kind(trimmed);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"icon": "", "kind": kind}),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_delete_turns_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["turnIds"])) {
        Ok(map) => map,
        Err(detail) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            )
        }
    };
    let Some(raw_ids) = parsed.get("turnIds").and_then(Value::as_array) else {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "turnIds required",
            Some("turnIds"),
            request_id,
        );
    };
    if raw_ids.is_empty() || raw_ids.len() > 256 {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "turnIds must contain 1..=256 items",
            Some("turnIds"),
            request_id,
        );
    }
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for item in raw_ids {
        let Some(s) = item.as_str().filter(|s| !s.is_empty() && s.len() <= 128) else {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "turnIds entries must be non-empty strings",
                Some("turnIds"),
                request_id,
            );
        };
        wanted.insert(s.to_owned());
    }
    let sorted_ids: Vec<String> = wanted.into_iter().collect();
    let mut id_refs: Vec<&str> = Vec::with_capacity(sorted_ids.len() + 1);
    id_refs.push(conv_id);
    for id in &sorted_ids {
        id_refs.push(id.as_str());
    }
    let cmd_id = delete_receipt_command_id("turn-delete", &id_refs);

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "turn_ids".to_owned(),
        Value::Array(sorted_ids.into_iter().map(Value::String).collect()),
    );

    let mut result = match routes.command("turn.delete", payload, Some(cmd_id)).await {
        Ok(val) => val,
        Err(err) => return native_turn_command_error(method, &err, "turn.delete", request_id),
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    raw_v3_ok(method, &result)
}

#[allow(clippy::too_many_arguments)]
async fn handle_create_lane_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "expectedProjectionRevision",
            "title",
            "anchorText",
            "parentSelection",
            "kind",
        ]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            )
        }
    };
    let Some(expected) = parsed
        .get("expectedProjectionRevision")
        .and_then(crate::routes::is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "expectedProjectionRevision required",
            Some("expectedProjectionRevision"),
            request_id,
        );
    };
    let title = parsed
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Branch")
        .to_owned();
    let anchor_text = parsed
        .get("anchorText")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let parent_selection = parsed
        .get("parentSelection")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let kind = parsed
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("branch")
        .to_owned();

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "parent_turn_id".to_owned(),
        Value::String(turn_id.to_owned()),
    );
    payload.insert("title".to_owned(), Value::String(title));
    payload.insert("anchor_text".to_owned(), Value::String(anchor_text));
    payload.insert(
        "parent_selection".to_owned(),
        Value::String(parent_selection),
    );
    payload.insert("kind".to_owned(), Value::String(kind));
    payload.insert(
        "expected_projection_revision".to_owned(),
        Value::from(expected),
    );
    let cmd_id = format!("turn-branch:{turn_id}:{expected}");

    let mut result = match routes
        .command("turn.branch.create", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => return native_turn_command_error(method, &err, "turn.lane.create", request_id),
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    raw_v3_ok(method, &result)
}

#[allow(clippy::too_many_arguments)]
async fn handle_delete_lane_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    lane_id: &str,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
    };
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "parent_turn_id".to_owned(),
        Value::String(turn_id.to_owned()),
    );
    payload.insert("lane_id".to_owned(), Value::String(lane_id.to_owned()));
    let cmd_id = delete_receipt_command_id("turn-branch-delete", &[conv_id, turn_id, lane_id]);

    let mut result = match routes
        .command("turn.branch.delete", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => return native_turn_command_error(method, &err, "turn.lane.delete", request_id),
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    raw_v3_ok(method, &result)
}

#[allow(clippy::too_many_arguments)]
async fn handle_queue_cancel_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    queue_id: &str,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        ));
    };
    if queue_id.is_empty() || queue_id.chars().count() > 256 {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid queue identity",
            None,
            request_id,
        ));
    }
    if conversation_has_active_worker_job(routes, owner_id, conv_id).await {
        return None;
    }
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("queue_id".to_owned(), Value::String(queue_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let cmd_id = format!("turn-queue-cancel:{conv_id}:{queue_id}");

    let mut result = match routes
        .command("turn.queue.cancel", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return Some(native_turn_command_error(
                method,
                &err,
                "turn.queue.cancel",
                request_id,
            ))
        }
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    Some(raw_v3_ok(method, &result))
}

#[allow(clippy::too_many_arguments)]
async fn handle_cancel_scheduled_compaction(
    routes: &NativeRoutes,
    conv_id: &str,
    compaction_req_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let valid_req_id = (1..=128).contains(&compaction_req_id.len())
        && compaction_req_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if !valid_req_id {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_request_id",
            "invalid_request_id",
            path,
            request_id,
        ));
    }
    let get_payload = scheduled_compaction_selector(conv_id, owner_id);

    let row = match routes.query("record.get", get_payload.clone()).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let mut cancelled = false;
    let mut applying = false;
    if let Some(obj) = row.as_object() {
        let ver = obj.get("version").and_then(Value::as_i64).unwrap_or(0);
        if let Some(val) = obj.get("value").and_then(Value::as_object) {
            if val.get("owner").and_then(Value::as_i64) == Some(owner_id)
                && val.get("conversationId").and_then(Value::as_str) == Some(conv_id)
                && val.get("requestId").and_then(Value::as_str) == Some(compaction_req_id)
                && ver >= 1
            {
                let mut del_payload = get_payload;
                del_payload.insert("expected_version".to_owned(), Value::from(ver));
                del_payload.insert("expected_value".to_owned(), Value::Object(val.clone()));
                let cmd_id = if val.contains_key("claim") {
                    // A later cancellation can observe the same marker after
                    // its worker settles. Give that request its own receipt.
                    let Ok(nonce) = random_hex(16) else {
                        return Some(crate::routes::v4_internal_error(
                            method, "Cannot assign a compaction cancellation identity", path, request_id,
                        ));
                    };
                    format!("working-view-compaction-clear:{compaction_req_id}:{nonce}")
                } else {
                    format!("working-view-compaction-clear:{compaction_req_id}")
                };
                match routes
                    .command("record.delete", del_payload, Some(cmd_id))
                    .await
                {
                    Ok(res) => {
                        cancelled = res.get("deleted").and_then(Value::as_bool).unwrap_or(false);
                        applying = res["applying"] == true;
                    }
                    Err(err) if err.code == "database_conflict" => {
                        cancelled = false;
                    }
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                }
            }
        }
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "cancelled": cancelled,
            "applying": applying,
        }),
        request_id,
    ))
}

fn scheduled_compaction_selector(conv_id: &str, owner_id: i64) -> Map<String, Value> {
    Map::from_iter([
        ("namespace".to_owned(), Value::from(SCHEDULED_COMPACTION_NAMESPACE)),
        ("key".to_owned(), Value::from(tofu_turn_lifecycle::diagnostic::scheduled_compaction_key(conv_id, owner_id))),
        ("conversation_id".to_owned(), Value::from(conv_id)),
        ("user_id".to_owned(), Value::from(owner_id)),
    ])
}

// ── Wave 5 Batch D: Search, Config/Settings Resolve, Export, Turn Sync,
//    Tool Results/Images/Effects, Turn Mutations, Autopilot, Flow Trace ──

const SEARCH_MAX_QUERY_CHARS: usize = 512;
const SEARCH_MAX_QUERY_TERMS: usize = 32;
const SEARCH_PAGE_RESULTS: usize = 50;
const MAX_TURN_IMAGES: i64 = 20;
const MAX_TURN_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_TURN_IMAGE_ENCODED_CHARS: usize = MAX_TURN_IMAGE_BYTES.div_ceil(3) * 4;
const SYNC_HEARTBEAT_INTERVAL_MS: i64 = 15_000;
const CONTEXT_EXPERIMENT_BLOCKS: [&str; 6] = [
    "cache",
    "tools",
    "responses",
    "orchestration",
    "context",
    "compaction",
];
const LAZY_READ_TOOLS: [&str; 9] = [
    "read_files",
    "search_files",
    "grep_search",
    "find_files",
    "list_dir",
    "get_conversation",
    "read_tool_artifact",
    "search_tool_artifact",
    "repo_map",
];
const COMMAND_TOOLS: [&str; 2] = ["run_command", "code_exec"];
const UNSAFE_TOOL_FLAGS: [&str; 10] = [
    "timedOut",
    "interrupted",
    "notRun",
    "background",
    "backgrounded",
    "backgroundCompleted",
    "rejected",
    "_rejected",
    "rejection",
    "error",
];
const UNSAFE_TOOL_STATUSES: [&str; 5] = ["error", "failed", "rejected", "interrupted", "running"];
const RESERVED_EXECUTION_FIELDS: [&str; 12] = [
    "_turnOwnerUserId",
    "_turnPrincipalKind",
    "_turnPrincipalSubject",
    "_turnPrincipalTenantId",
    "_turnPrincipalScopes",
    "_turnExecutionCaps",
    "_manualDetectAdmission",
    "_trustedProjectDispatch",
    "_coordinatorDispatch",
    "_dispatchAuthority",
    "_workerExecutionIdentity",
    "_workspaceTaskId",
];

fn server_boot_id() -> &'static str {
    static BOOT_ID: OnceLock<String> = OnceLock::new();
    BOOT_ID.get_or_init(|| random_hex(16).unwrap_or_else(|_| format!("boot-{}", now_millis())))
}

fn json_val_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn const_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Pure-Rust RFC 7693 BLAKE2s with personalization (`#forbid(unsafe_code)`).
fn blake2s_personalized(input: &[u8], out_len: usize, person: &[u8]) -> Vec<u8> {
    const IV: [u32; 8] = [
        0x6A09_E667,
        0xBB67_AE85,
        0x3C6E_F372,
        0xA54F_F53A,
        0x510E_527F,
        0x9B05_688C,
        0x1F83_D9AB,
        0x5BE0_CD19,
    ];
    const SIGMA: [[usize; 16]; 10] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
        [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
        [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
        [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
        [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
        [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
        [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
        [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
        [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    ];
    let mut param = [0u8; 32];
    param[0] = out_len as u8;
    param[2] = 1;
    param[3] = 1;
    let plen = person.len().min(8);
    param[24..24 + plen].copy_from_slice(&person[..plen]);

    let mut h = IV;
    for (i, slot) in h.iter_mut().enumerate() {
        *slot ^= u32::from_le_bytes([
            param[4 * i],
            param[4 * i + 1],
            param[4 * i + 2],
            param[4 * i + 3],
        ]);
    }
    let compress = |h: &mut [u32; 8], block: &[u8; 64], t: u64, last: bool| {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        let mut v = [0u32; 16];
        v[..8].copy_from_slice(h);
        v[8..].copy_from_slice(&IV);
        v[12] ^= t as u32;
        v[13] ^= (t >> 32) as u32;
        if last {
            v[14] = !v[14];
        }
        #[inline]
        fn g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
            v[d] = (v[d] ^ v[a]).rotate_right(16);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(12);
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
            v[d] = (v[d] ^ v[a]).rotate_right(8);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(7);
        }
        for s in &SIGMA {
            g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
            g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
            g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
            g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
            g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
            g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
            g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
            g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
        }
        for i in 0..8 {
            h[i] ^= v[i] ^ v[i + 8];
        }
    };

    if input.is_empty() {
        compress(&mut h, &[0u8; 64], 0, true);
    } else {
        let mut offset = 0usize;
        let mut t = 0u64;
        while input.len() - offset > 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[offset..offset + 64]);
            t += 64;
            compress(&mut h, &block, t, false);
            offset += 64;
        }
        let rem = input.len() - offset;
        let mut block = [0u8; 64];
        block[..rem].copy_from_slice(&input[offset..]);
        t += rem as u64;
        compress(&mut h, &block, t, true);
    }
    let mut out = Vec::with_capacity(32);
    for word in h {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(out_len);
    out
}

fn turn_image_owner_scope(user_id: i64, conv_id: &str) -> String {
    let mut material = Vec::with_capacity(32 + conv_id.len());
    material.extend_from_slice(user_id.to_string().as_bytes());
    material.push(0);
    material.extend_from_slice(conv_id.as_bytes());
    let digest = blake2s_personalized(&material, 12, b"tofuimg");
    hex::encode(digest)
}

fn is_lower_hex_of_len(s: &str, expected: usize) -> bool {
    s.len() == expected && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn decode_standard_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' || (b & 0x0f) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return None;
            }
            let c = val(chunk[2])?;
            if (c & 0x03) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

fn sniff_image_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG") {
        return Some("image/png");
    }
    if head.starts_with(b"\xff\xd8") {
        return Some("image/jpeg");
    }
    if head.starts_with(b"GIF8") {
        return Some("image/gif");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

// ── 1. GET /api/v4/conversations/search ───────────────────────────────

async fn handle_search_conversations(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let params = parse_query_multi(query);
    let raw_q = query_first(&params, "q").unwrap_or("");
    let raw_cursor = query_first(&params, "cursor").filter(|s| !s.is_empty());

    if raw_q.chars().count() > SEARCH_MAX_QUERY_CHARS
        || raw_q.split_whitespace().count() > SEARCH_MAX_QUERY_TERMS
    {
        return v4_bad_request(method, "Search query is too long", path, request_id);
    }
    if raw_q.contains('\0') {
        return v4_bad_request(method, "Search query contains NUL", path, request_id);
    }
    let normalized = raw_q.trim().to_lowercase();
    if normalized.chars().count() > SEARCH_MAX_QUERY_CHARS {
        return v4_bad_request(method, "Search query is too long", path, request_id);
    }
    if let Some(c) = raw_cursor {
        if c.chars().count() > 8192 {
            return v4_bad_request(method, "Invalid search cursor", path, request_id);
        }
    }
    if normalized.chars().count() < 2 {
        return v4_conditional_read_response(
            method,
            headers,
            &json!({
                "items": [],
                "nextCursor": Value::Null,
                "coverage": "ready",
                "coverageReasons": [],
            }),
            request_id,
        );
    }

    let mut search_payload = Map::new();
    search_payload.insert("user_id".to_owned(), Value::from(user_id));
    search_payload.insert("query".to_owned(), Value::String(normalized));
    search_payload.insert("limit".to_owned(), Value::from(SEARCH_PAGE_RESULTS as i64));
    search_payload.insert("snippet_radius".to_owned(), Value::from(40));
    search_payload.insert("page".to_owned(), Value::Bool(true));
    if let Some(c) = raw_cursor {
        search_payload.insert("cursor".to_owned(), Value::String(c.to_owned()));
    }

    let page = match routes.query("conversation.search", search_payload).await {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, true),
    };
    let Some(page_obj) = page.as_object() else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_protocol_error",
            "Storage protocol error",
            "Invalid conversation search response",
            path,
            request_id,
        );
    };
    let Some(raw_items) = page_obj.get("items").and_then(Value::as_array) else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_protocol_error",
            "Storage protocol error",
            "Invalid conversation search response",
            path,
            request_id,
        );
    };
    let hits: Vec<&Value> = raw_items.iter().take(SEARCH_PAGE_RESULTS).collect();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let mut ids: Vec<String> = Vec::new();
    for hit in &hits {
        if let Some(id_val) = hit.as_object().and_then(|h| h.get("id")) {
            if json_val_truthy(Some(id_val)) {
                let s = value_to_py_str(id_val);
                if seen_ids.insert(s.clone()) {
                    ids.push(s);
                }
            }
        }
    }

    let documents: Vec<Value> = if ids.is_empty() {
        Vec::new()
    } else {
        let mut list_payload = Map::new();
        list_payload.insert("user_id".to_owned(), Value::from(user_id));
        list_payload.insert(
            "ids".to_owned(),
            Value::Array(ids.iter().cloned().map(Value::String).collect()),
        );
        list_payload.insert("include_messages".to_owned(), Value::Bool(false));
        list_payload.insert("settings_keys".to_owned(), Value::Array(Vec::new()));
        list_payload.insert("limit".to_owned(), Value::from(ids.len() as i64));
        match routes.query("conversation.list", list_payload).await {
            Ok(Value::Array(arr)) => arr,
            Ok(Value::Object(obj)) => obj
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            Ok(_) => Vec::new(),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, true),
        }
    };

    let mut metadata_by_id: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    for doc in &documents {
        if let Some(meta) = doc.get("metadata").and_then(Value::as_object) {
            if let Some(id_val) = meta.get("id") {
                metadata_by_id.insert(value_to_py_str(id_val), meta);
            }
        }
    }

    let mut out_items: Vec<Value> = Vec::new();
    for hit in hits {
        let Some(hobj) = hit.as_object() else {
            continue;
        };
        let hid = hobj
            .get("id")
            .filter(|v| json_val_truthy(Some(v)))
            .map(value_to_py_str)
            .unwrap_or_default();
        let Some(row) = metadata_by_id.get(&hid) else {
            continue;
        };
        let field = hobj
            .get("match_field")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String("content".to_owned()));
        let turn_id = hobj.get("turn_id").cloned().unwrap_or(Value::Null);
        let ordinal = hobj.get("ordinal").cloned().unwrap_or(Value::Null);
        if !turn_id.is_null() {
            let valid_tid = turn_id.as_str().is_some_and(|s| !s.is_empty());
            let valid_ord = crate::routes::is_strict_int(&ordinal).is_some();
            if !valid_tid || !valid_ord {
                return v4_problem(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "storage_protocol_error",
                    "Storage protocol error",
                    "Invalid conversation search hit turn",
                    path,
                    request_id,
                );
            }
        }
        let row_id = row.get("id").map(value_to_py_str).unwrap_or_default();
        let title: String = row
            .get("title")
            .filter(|v| json_val_truthy(Some(v)))
            .map(value_to_py_str)
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        let snippet = hobj
            .get("snippet")
            .filter(|v| json_val_truthy(Some(v)))
            .map(value_to_py_str)
            .unwrap_or_default();
        let match_ord = if turn_id.is_null() {
            Value::Null
        } else {
            ordinal
        };
        out_items.push(json!({
            "id": row_id,
            "matchField": field,
            "matchSnippet": snippet,
            "matchRole": hobj.get("role").cloned().unwrap_or(Value::Null),
            "matchTurnId": turn_id,
            "matchTurnOrdinal": match_ord,
            "conversation": {
                "id": row_id,
                "title": title,
                "createdAt": row.get("created_at").and_then(crate::routes::is_strict_int).unwrap_or(0),
                "updatedAt": row.get("updated_at").and_then(crate::routes::is_strict_int).unwrap_or(0),
                "msgCount": row.get("msg_count").and_then(crate::routes::is_strict_int).unwrap_or(0),
                "rev": row.get("rev").and_then(crate::routes::is_strict_int).unwrap_or(0),
                "settings": {},
            },
        }));
    }
    let next_cursor = page_obj.get("next_cursor").cloned().unwrap_or(Value::Null);
    let coverage = page_obj
        .get("coverage")
        .filter(|v| json_val_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String("indexing".to_owned()));
    let reasons: Vec<Value> = page_obj
        .get("coverage_reasons")
        .and_then(Value::as_array)
        .map(|a| a.iter().take(8).cloned().collect())
        .unwrap_or_default();

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "items": out_items,
            "nextCursor": next_cursor,
            "coverage": coverage,
            "coverageReasons": reasons,
        }),
        request_id,
    )
}

// ── 2-4. Config & Settings Resolution ─────────────────────────────────

fn canonicalise_model_id(val: Option<&Value>) -> String {
    let Some(s) = val.and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    match s {
        "qwen" | "low" => "qwen3.6-plus",
        "gemini" | "gemini_flash" => "gemini-3-flash-preview",
        "minimax" => "MiniMax-M2.7",
        "doubao" => "Doubao-Seed-2.0-pro",
        "opus" | "medium" | "high" | "xhigh" | "max" => "aws.claude-opus-4.7",
        "gpt-5.6-pro" => "gpt-5.6",
        other => other,
    }
    .to_owned()
}

fn extract_legacy_thinking_depth(val: Option<&Value>) -> Option<String> {
    match val.and_then(Value::as_str) {
        Some(d @ ("medium" | "high" | "xhigh" | "max")) => Some(d.to_owned()),
        _ => None,
    }
}

fn coerce_bool_opt(val: Option<&Value>, default: bool) -> bool {
    match val {
        None | Some(Value::Null) => default,
        Some(v) => json_val_truthy(Some(v)),
    }
}

fn normalize_external_runtime(raw: Option<&Value>) -> Option<Value> {
    let obj = raw?.as_object()?;
    let runtime = py_truthy_str(obj.get("runtime")).trim().to_owned();
    let subscription = py_truthy_str(obj.get("subscription")).trim().to_owned();
    if (runtime.as_str(), subscription.as_str()) == ("acp", "antigravity") {
        Some(json!({"runtime": runtime, "subscription": subscription}))
    } else {
        None
    }
}

pub(super) fn normalize_model_ref(raw: Option<&Value>) -> Option<Map<String, Value>> {
    let obj = raw?.as_object()?;
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["creator_id", "model_id"] && keys != ["offering_id", "provider_id"] {
        return None;
    }
    let mut out = Map::new();
    for (k, v) in obj {
        let s = value_to_py_str(v).trim().to_owned();
        if s.is_empty() {
            return None;
        }
        out.insert(k.clone(), Value::String(s));
    }
    Some(out)
}

fn parse_active_flow(val: Option<&Value>) -> (String, String) {
    let Some(s) = val.and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return (String::new(), String::new());
    };
    if let Some(name) = s.strip_prefix("builtin:") {
        if name == "autopilot" {
            return ("autopilot".to_owned(), String::new());
        }
        return (String::new(), String::new());
    }
    (String::new(), s.to_owned())
}

fn remote_worktree_enabled() -> bool {
    std::env::var("TOFU_REMOTE_WORKTREE")
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn parse_remote_path(project_path: &str) -> Option<(String, String)> {
    let rest = project_path.strip_prefix("remote:")?;
    let (agent_id, root) = rest.split_once(':')?;
    let a = agent_id.trim();
    let r = root.trim();
    if a.is_empty() || r.is_empty() {
        None
    } else {
        Some((a.to_owned(), r.to_owned()))
    }
}

fn normalize_interaction_mode_runtime(mut out: Map<String, Value>) -> Map<String, Value> {
    out.remove("endpointMode");
    out.remove("endpointEnabled");
    if out.get("planMode") == Some(&Value::Bool(true)) {
        out.insert("humanGuidanceEnabled".to_owned(), Value::Bool(true));
        out.insert("autopilot".to_owned(), Value::Bool(false));
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("activeFlow".to_owned(), Value::String(String::new()));
        out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
        out.remove("flowDefinition");
        out.remove("flowBuiltin");
        out.remove("flowId");
        return out;
    }
    let flow_selected = out
        .get("activeFlow")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || json_val_truthy(out.get("flowDefinition"))
        || json_val_truthy(out.get("flowBuiltin"))
        || json_val_truthy(out.get("flowId"));
    if flow_selected {
        out.insert("autopilot".to_owned(), Value::Bool(false));
        out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
    } else if out.get("autopilot") == Some(&Value::Bool(true))
        || out.get("autopilotEnabled") == Some(&Value::Bool(true))
    {
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
    } else if out.get("delegateMode") == Some(&Value::Bool(true)) {
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
    }
    out
}

fn normalize_interaction_mode_settings(mut out: Map<String, Value>) -> Map<String, Value> {
    out.remove("endpointEnabled");
    if out.get("planMode") == Some(&Value::Bool(true)) {
        out.insert("humanGuidanceEnabled".to_owned(), Value::Bool(true));
        out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("activeFlow".to_owned(), Value::String(String::new()));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
        return out;
    }
    if out
        .get("activeFlow")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
    } else if out.get("autopilotEnabled") == Some(&Value::Bool(true)) {
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
    } else if out.get("delegateMode") == Some(&Value::Bool(true)) {
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
    }
    out
}

fn resolve_conv_config_map(
    conv: &Map<String, Value>,
    ov: &Map<String, Value>,
    defaults: &Map<String, Value>,
    is_active: bool,
) -> Map<String, Value> {
    fn first_defined<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
        match a {
            Some(v) if !v.is_null() => Some(v),
            _ => b,
        }
    }
    fn pick_val<'a>(
        is_active: bool,
        a: Option<&'a Value>,
        b: Option<&'a Value>,
    ) -> Option<&'a Value> {
        if is_active {
            a
        } else {
            b
        }
    }
    let server_model = defaults
        .get("serverModel")
        .filter(|v| json_val_truthy(Some(v)));
    let model_active_raw = first_defined(ov.get("model"), server_model);
    let model_inactive_raw = first_defined(conv.get("model"), server_model);
    let model_raw = pick_val(is_active, model_active_raw, model_inactive_raw);
    let model = canonicalise_model_id(model_raw);

    let mut model_ref = normalize_model_ref(pick_val(
        is_active,
        ov.get("modelRef"),
        conv.get("modelRef"),
    ));
    let mut preferred_provider_id = py_truthy_str(pick_val(
        is_active,
        ov.get("preferredProviderId"),
        conv.get("preferredProviderId"),
    ))
    .trim()
    .to_owned();
    let external_runtime = normalize_external_runtime(pick_val(
        is_active,
        ov.get("externalRuntime"),
        conv.get("externalRuntime"),
    ));
    if external_runtime.is_some() {
        model_ref = None;
        preferred_provider_id.clear();
    }

    let legacy_depth = extract_legacy_thinking_depth(model_raw);
    let thinking_depth: Value = if is_active {
        ov.get("thinkingDepth")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .or_else(|| legacy_depth.clone().map(Value::String))
            .unwrap_or(Value::Null)
    } else {
        conv.get("thinkingDepth")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .or_else(|| legacy_depth.clone().map(Value::String))
            .unwrap_or(Value::Null)
    };
    let thinking_enabled_default: Value = if json_val_truthy(Some(&thinking_depth)) {
        Value::Bool(!matches!(thinking_depth.as_str(), Some("off" | "default")))
    } else {
        defaults
            .get("thinkingEnabled")
            .cloned()
            .unwrap_or(Value::Null)
    };
    let thinking_enabled: Value = match pick_val(
        is_active,
        ov.get("thinkingEnabled"),
        conv.get("thinkingEnabled"),
    ) {
        Some(v) if !v.is_null() => Value::Bool(json_val_truthy(Some(v))),
        _ => thinking_enabled_default,
    };

    let max_tokens = ov
        .get("maxTokens")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            defaults
                .get("maxTokens")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .cloned()
        .unwrap_or_else(|| json!(128_000));
    let system_prompt = ov
        .get("systemPrompt")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            defaults
                .get("systemPrompt")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let system_prompt_mode = ov
        .get("systemPromptMode")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            defaults
                .get("systemPromptMode")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .cloned()
        .unwrap_or_else(|| Value::String("append".to_owned()));
    let system_prompt_blocks = ov
        .get("systemPromptBlocks")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            defaults
                .get("systemPromptBlocks")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .cloned()
        .unwrap_or_else(|| json!({}));
    let temperature = if ov.contains_key("temperature") {
        ov.get("temperature").cloned().unwrap_or(Value::Null)
    } else {
        defaults.get("temperature").cloned().unwrap_or(Value::Null)
    };
    let search_mode = if is_active {
        ov.get("searchMode").cloned().unwrap_or(Value::Null)
    } else {
        conv.get("searchMode")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String("multi".to_owned()))
    };
    let project_path_val = if is_active {
        if let Some(v) = ov.get("projectPath") {
            v.clone()
        } else {
            conv.get("projectPath")
                .filter(|v| json_val_truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()))
        }
    } else {
        conv.get("projectPath")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()))
    };
    let project_paths = if is_active {
        ov.get("projectPaths")
            .or_else(|| conv.get("projectPaths"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        conv.get("projectPaths")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let read_only_paths = if is_active {
        ov.get("readOnlyPaths")
            .or_else(|| conv.get("readOnlyPaths"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        conv.get("readOnlyPaths")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    let auto_apply = if is_active {
        coerce_bool_opt(
            ov.get("autoApply"),
            coerce_bool_opt(conv.get("autoApply"), true),
        )
    } else {
        coerce_bool_opt(conv.get("autoApply"), true)
    };
    let browser_enabled = if is_active {
        coerce_bool_opt(ov.get("browserEnabled"), true)
    } else {
        coerce_bool_opt(conv.get("browserEnabled"), false)
    };
    let auto_translate = if conv.get("autoTranslate").is_some_and(|v| !v.is_null()) {
        coerce_bool_opt(
            conv.get("autoTranslate"),
            coerce_bool_opt(ov.get("autoTranslate"), false),
        )
    } else {
        coerce_bool_opt(ov.get("autoTranslate"), false)
    };
    let lang_correction = coerce_bool_opt(
        ov.get("langCorrectionEnabled"),
        if conv
            .get("langCorrectionEnabled")
            .is_some_and(|v| !v.is_null())
        {
            coerce_bool_opt(conv.get("langCorrectionEnabled"), true)
        } else {
            true
        },
    );
    let ui_lang = pick_val(is_active, ov.get("uiLang"), conv.get("uiLang"))
        .filter(|v| json_val_truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let active_flow_raw = pick_val(is_active, ov.get("activeFlow"), conv.get("activeFlow"));
    let (flow_builtin, flow_id) = parse_active_flow(active_flow_raw);
    let active_flow = active_flow_raw
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let plan_mode = if is_active {
        coerce_bool_opt(
            ov.get("planMode"),
            coerce_bool_opt(conv.get("planMode"), false),
        )
    } else {
        coerce_bool_opt(conv.get("planMode"), false)
    };
    let delegate_mode = if is_active {
        coerce_bool_opt(
            ov.get("delegateMode"),
            coerce_bool_opt(conv.get("delegateMode"), false),
        )
    } else {
        coerce_bool_opt(conv.get("delegateMode"), false)
    };

    let mut out = Map::new();
    out.insert("maxTokens".to_owned(), max_tokens);
    out.insert("thinkingEnabled".to_owned(), thinking_enabled);
    out.insert("model".to_owned(), Value::String(model.clone()));
    out.insert("preset".to_owned(), Value::String(model));
    out.insert(
        "modelRef".to_owned(),
        model_ref.map(Value::Object).unwrap_or(Value::Null),
    );
    out.insert(
        "preferredProviderId".to_owned(),
        Value::String(preferred_provider_id.clone()),
    );
    out.insert(
        "externalRuntime".to_owned(),
        external_runtime.unwrap_or(Value::Null),
    );
    out.insert(
        "routing".to_owned(),
        if !preferred_provider_id.is_empty() {
            json!({"preferred_provider_id": preferred_provider_id})
        } else {
            json!({})
        },
    );
    out.insert("systemPrompt".to_owned(), system_prompt);
    out.insert("systemPromptMode".to_owned(), system_prompt_mode);
    out.insert("systemPromptBlocks".to_owned(), system_prompt_blocks);
    out.insert("thinkingDepth".to_owned(), thinking_depth);
    out.insert("temperature".to_owned(), temperature);
    out.insert("searchMode".to_owned(), search_mode);
    out.insert(
        "fetchEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("fetchEnabled"), true)
        } else {
            coerce_bool_opt(conv.get("fetchEnabled"), false)
        }),
    );
    out.insert(
        "codeExecEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("codeExecEnabled"), false)
        } else {
            coerce_bool_opt(conv.get("codeExecEnabled"), false)
        }),
    );
    out.insert(
        "memoryEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("memoryEnabled"), true)
        } else if conv.get("memoryEnabled").is_some_and(|v| !v.is_null()) {
            coerce_bool_opt(conv.get("memoryEnabled"), true)
        } else {
            true
        }),
    );
    out.insert(
        "schedulerEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("schedulerEnabled"), false)
        } else {
            coerce_bool_opt(conv.get("schedulerEnabled"), false)
        }),
    );
    out.insert("projectPath".to_owned(), project_path_val);
    out.insert("project_remote".to_owned(), Value::Null);
    out.insert("projectPaths".to_owned(), Value::Array(project_paths));
    out.insert("readOnlyPaths".to_owned(), Value::Array(read_only_paths));
    out.insert("autoApply".to_owned(), Value::Bool(auto_apply));
    out.insert("browserEnabled".to_owned(), Value::Bool(browser_enabled));
    out.insert(
        "desktopEnabled".to_owned(),
        Value::Bool(if is_active {
            true
        } else {
            coerce_bool_opt(conv.get("desktopEnabled"), false)
        }),
    );
    out.insert(
        "convDesktopEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("desktopEnabled"), false)),
    );
    out.insert(
        "imageGenEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("imageGenEnabled"), false)
        } else {
            coerce_bool_opt(conv.get("imageGenEnabled"), false)
        }),
    );
    out.insert(
        "humanGuidanceEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("humanGuidanceEnabled"), false)
        } else {
            coerce_bool_opt(conv.get("humanGuidanceEnabled"), false)
        }),
    );
    out.insert(
        "autopilot".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("autopilot"), false)
        } else {
            coerce_bool_opt(conv.get("autopilotEnabled"), false)
        }),
    );
    out.insert("autoTranslate".to_owned(), Value::Bool(auto_translate));
    out.insert(
        "langCorrectionEnabled".to_owned(),
        Value::Bool(lang_correction),
    );
    out.insert("uiLang".to_owned(), ui_lang);
    out.insert(
        "browserClientId".to_owned(),
        if browser_enabled {
            ov.get("browserClientId")
                .filter(|v| json_val_truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    );
    out.insert("planMode".to_owned(), Value::Bool(plan_mode));
    out.insert("delegateMode".to_owned(), Value::Bool(delegate_mode));
    if let Some(cm) = pick_val(is_active, ov.get("chatMode"), conv.get("chatMode"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("chatMode".to_owned(), Value::String(cm.to_lowercase()));
    }
    out.insert("activeFlow".to_owned(), Value::String(active_flow));
    out.insert("flowBuiltin".to_owned(), Value::String(flow_builtin));
    out.insert("flowId".to_owned(), Value::String(flow_id));
    for block in CONTEXT_EXPERIMENT_BLOCKS {
        let val = ov
            .get(block)
            .filter(|v| v.is_object())
            .or_else(|| defaults.get(block).filter(|v| v.is_object()));
        if let Some(v) = val {
            out.insert(block.to_owned(), v.clone());
        }
    }
    if remote_worktree_enabled() {
        let p = py_truthy_str(out.get("projectPath"));
        if let Some((agent_id, root)) = parse_remote_path(&p) {
            out.insert(
                "project_remote".to_owned(),
                json!({"agent_id": agent_id, "root": root}),
            );
            out.insert("projectPath".to_owned(), Value::String(String::new()));
        }
    }
    normalize_interaction_mode_runtime(out)
}

pub(super) fn resolve_conv_settings_map(
    conv: &Map<String, Value>,
    ov: &Map<String, Value>,
) -> Map<String, Value> {
    let server_model = ov.get("serverModel").filter(|v| json_val_truthy(Some(v)));
    let choice = if json_val_truthy(conv.get("model"))
        || json_val_truthy(conv.get("modelRef"))
        || json_val_truthy(conv.get("externalRuntime"))
    {
        conv
    } else {
        ov
    };
    let mut raw_model_owned = choice
        .get("model")
        .filter(|v| json_val_truthy(Some(v)))
        .or(server_model)
        .cloned();
    let external_runtime = normalize_external_runtime(choice.get("externalRuntime"));
    let model_ref = if external_runtime.is_none() {
        normalize_model_ref(choice.get("modelRef"))
    } else {
        None
    };
    if let Some(ref mr) = model_ref {
        if let Some(mid) = mr.get("model_id").filter(|v| json_val_truthy(Some(v))) {
            raw_model_owned = Some(mid.clone());
        }
    }
    let model = canonicalise_model_id(raw_model_owned.as_ref());
    let preferred_provider_id = if external_runtime.is_some() {
        String::new()
    } else {
        py_truthy_str(choice.get("preferredProviderId"))
            .trim()
            .to_owned()
    };
    let legacy_depth = extract_legacy_thinking_depth(raw_model_owned.as_ref());
    let raw_image_count = conv
        .get("imageGenCount")
        .or_else(|| ov.get("imageGenCount"));
    let image_count = match raw_image_count {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(1),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(1),
        Some(Value::Bool(true)) => 1,
        Some(Value::Bool(false)) => 0,
        _ => 1,
    }
    .clamp(1, 16);
    let raw_aspect = conv
        .get("imageGenAspect")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            ov.get("imageGenAspect")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .map(value_to_py_str)
        .unwrap_or_else(|| "1:1".to_owned());
    let image_aspect = if matches!(raw_aspect.as_str(), "1:1" | "16:9" | "9:16" | "4:3" | "3:4") {
        raw_aspect
    } else {
        "1:1".to_owned()
    };
    let raw_res = conv
        .get("imageGenResolution")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            ov.get("imageGenResolution")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .map(value_to_py_str)
        .unwrap_or_else(|| "1K".to_owned())
        .to_uppercase();
    let image_resolution = if matches!(raw_res.as_str(), "1K" | "2K") {
        raw_res
    } else {
        "1K".to_owned()
    };
    let image_gen_provider_id: String = if let Some(v) = conv.get("imageGenProviderId") {
        if v.is_null() {
            py_truthy_str(ov.get("imageGenProviderId"))
        } else {
            value_to_py_str(v)
        }
    } else {
        py_truthy_str(ov.get("imageGenProviderId"))
    }
    .trim()
    .chars()
    .take(256)
    .collect();
    let thinking_depth = conv
        .get("thinkingDepth")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| ov.get("thinkingDepth").filter(|v| json_val_truthy(Some(v))))
        .cloned()
        .or_else(|| legacy_depth.map(Value::String))
        .unwrap_or(Value::Null);
    let search_mode = conv
        .get("searchMode")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| ov.get("searchMode").filter(|v| json_val_truthy(Some(v))))
        .cloned()
        .unwrap_or_else(|| Value::String("multi".to_owned()));
    let active_flow = conv
        .get("activeFlow")
        .and_then(Value::as_str)
        .or_else(|| ov.get("activeFlow").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let auto_translate = if conv.get("autoTranslate").is_some_and(|v| !v.is_null()) {
        coerce_bool_opt(
            conv.get("autoTranslate"),
            coerce_bool_opt(ov.get("autoTranslate"), false),
        )
    } else {
        coerce_bool_opt(ov.get("autoTranslate"), false)
    };
    let mut out = Map::new();
    out.insert("model".to_owned(), Value::String(model.clone()));
    out.insert("preset".to_owned(), Value::String(model));
    out.insert(
        "modelRef".to_owned(),
        model_ref.map(Value::Object).unwrap_or(Value::Null),
    );
    out.insert(
        "preferredProviderId".to_owned(),
        Value::String(preferred_provider_id),
    );
    out.insert(
        "externalRuntime".to_owned(),
        external_runtime.unwrap_or(Value::Null),
    );
    out.insert("thinkingDepth".to_owned(), thinking_depth);
    out.insert("searchMode".to_owned(), search_mode);
    out.insert(
        "fetchEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("fetchEnabled"), false)),
    );
    out.insert(
        "codeExecEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("codeExecEnabled"), false)),
    );
    out.insert(
        "browserEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("browserEnabled"), false)),
    );
    out.insert(
        "desktopEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("desktopEnabled"), false)),
    );
    out.insert(
        "memoryEnabled".to_owned(),
        Value::Bool(if conv.get("memoryEnabled").is_some_and(|v| !v.is_null()) {
            coerce_bool_opt(conv.get("memoryEnabled"), true)
        } else {
            true
        }),
    );
    out.insert(
        "schedulerEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("schedulerEnabled"), false)),
    );
    out.insert(
        "autopilotEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("autopilotEnabled"), false)),
    );
    out.insert(
        "imageGenEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("imageGenEnabled"), false)),
    );
    out.insert(
        "imageGenMode".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("imageGenMode"), false)),
    );
    out.insert(
        "imageGenModel".to_owned(),
        Value::String(canonicalise_model_id(
            conv.get("imageGenModel")
                .filter(|v| json_val_truthy(Some(v)))
                .or_else(|| ov.get("imageGenModel").filter(|v| json_val_truthy(Some(v)))),
        )),
    );
    out.insert(
        "imageGenProviderId".to_owned(),
        Value::String(image_gen_provider_id),
    );
    out.insert("imageGenCount".to_owned(), Value::from(image_count));
    out.insert("imageGenAspect".to_owned(), Value::String(image_aspect));
    out.insert(
        "imageGenResolution".to_owned(),
        Value::String(image_resolution),
    );
    out.insert(
        "humanGuidanceEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("humanGuidanceEnabled"), false)),
    );
    out.insert("activeFlow".to_owned(), Value::String(active_flow));
    out.insert(
        "projectPath".to_owned(),
        conv.get("projectPath")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    out.insert(
        "projectPaths".to_owned(),
        Value::Array(
            conv.get("projectPaths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    out.insert(
        "readOnlyPaths".to_owned(),
        Value::Array(
            conv.get("readOnlyPaths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    out.insert("autoTranslate".to_owned(), Value::Bool(auto_translate));
    out.insert(
        "folderId".to_owned(),
        conv.get("folderId")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "autoApply".to_owned(),
        Value::Bool(coerce_bool_opt(
            conv.get("autoApply"),
            coerce_bool_opt(ov.get("autoApply"), true),
        )),
    );
    out.insert(
        "uiLang".to_owned(),
        conv.get("uiLang")
            .filter(|v| json_val_truthy(Some(v)))
            .or_else(|| ov.get("uiLang").filter(|v| json_val_truthy(Some(v))))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "planMode".to_owned(),
        Value::Bool(coerce_bool_opt(
            conv.get("planMode"),
            coerce_bool_opt(ov.get("planMode"), false),
        )),
    );
    out.insert(
        "delegateMode".to_owned(),
        Value::Bool(coerce_bool_opt(
            conv.get("delegateMode"),
            coerce_bool_opt(ov.get("delegateMode"), false),
        )),
    );
    if let Some(cm) = conv
        .get("chatMode")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| ov.get("chatMode").filter(|v| json_val_truthy(Some(v))))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("chatMode".to_owned(), Value::String(cm.to_lowercase()));
    }
    normalize_interaction_mode_settings(out)
}

fn optional_object_field(
    body: &Map<String, Value>,
    field: &str,
) -> Result<Option<Map<String, Value>>, String> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m.clone())),
        Some(_) => Err(format!("{field} must be an object")),
    }
}

fn handle_resolve_config(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "conv_settings",
            "include_settings",
            "is_active",
            "overrides",
            "server_defaults",
            "settings_conv_settings",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let conv_settings = match optional_object_field(&parsed, "conv_settings") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let overrides = match optional_object_field(&parsed, "overrides") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let server_defaults = match optional_object_field(&parsed, "server_defaults") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let is_active = match parsed.get("is_active") {
        None => true,
        Some(v) => json_val_truthy(Some(v)),
    };
    let include_settings = match parsed.get("include_settings") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return v4_bad_request(
                method,
                "include_settings must be a boolean",
                path,
                request_id,
            );
        }
    };
    let mut resolved =
        resolve_conv_config_map(&conv_settings, &overrides, &server_defaults, is_active);
    if include_settings {
        let settings_conv = match optional_object_field(&parsed, "settings_conv_settings") {
            Ok(Some(m)) => m,
            Ok(None) => conv_settings,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        let settings_resolved = resolve_conv_settings_map(&settings_conv, &overrides);
        resolved.insert("settings".to_owned(), Value::Object(settings_resolved));
    }
    v4_json_response(method, StatusCode::OK, &Value::Object(resolved), request_id)
}

fn handle_resolve_settings(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["conv_settings", "overrides"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let conv_settings = match optional_object_field(&parsed, "conv_settings") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let overrides = match optional_object_field(&parsed, "overrides") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let resolved = resolve_conv_settings_map(&conv_settings, &overrides);
    v4_json_response(method, StatusCode::OK, &Value::Object(resolved), request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_patch_resolved_settings(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["conv_settings", "overrides"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let conv_settings = match optional_object_field(&parsed, "conv_settings") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let overrides = match optional_object_field(&parsed, "overrides") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let resolved = resolve_conv_settings_map(&conv_settings, &overrides);
    let filtered = public_settings(Some(&Value::Object(resolved)), false);
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), filtered);
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_not_found(method, "Conversation not found", path, request_id);
    };
    if obj.get("missing").and_then(Value::as_bool) == Some(true) {
        return v4_not_found(method, "Conversation not found", path, request_id);
    }
    if obj.get("applied").and_then(Value::as_bool) != Some(true) {
        return v4_conflict(method, "conversation_changed", path, request_id);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

// ── 5. GET /api/v4/conversations/{id}/export?format=markdown ──────────

fn export_extract_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut texts = Vec::new();
            for part in arr {
                match part {
                    Value::Object(obj) => {
                        let ptype = obj.get("type").and_then(Value::as_str);
                        if ptype == Some("text") {
                            texts.push(
                                obj.get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            );
                        } else if ptype == Some("image_url") {
                            texts.push("[image]".to_owned());
                        }
                    }
                    Value::String(s) => texts.push(s.clone()),
                    _ => {}
                }
            }
            texts.join("\n")
        }
        other if json_val_truthy(Some(other)) => value_to_py_str(other),
        _ => String::new(),
    }
}

fn export_truncate(text: &str, max_len: usize) -> String {
    let cleaned = text.replace('\n', " ");
    let trimmed = cleaned.trim();
    if trimmed.chars().count() > max_len {
        let prefix: String = trimmed.chars().take(max_len).collect();
        format!("{prefix}...")
    } else {
        trimmed.to_owned()
    }
}

fn export_extract_result_text(result: &Value) -> String {
    match result {
        Value::String(s) => s.clone(),
        Value::Object(obj) => {
            if let Some(v) = obj.get("text") {
                return value_to_py_str(v);
            }
            if let Some(v) = obj.get("content") {
                return value_to_py_str(v);
            }
            if let (Some(t), Some(s)) = (obj.get("title"), obj.get("snippet")) {
                return format!("{}: {}", value_to_py_str(t), value_to_py_str(s));
            }
            if let (Some(t), Some(u)) = (obj.get("title"), obj.get("url")) {
                return format!("{} — {}", value_to_py_str(t), value_to_py_str(u));
            }
            serde_json::to_string(result)
                .unwrap_or_default()
                .chars()
                .take(2000)
                .collect()
        }
        other if json_val_truthy(Some(other)) => {
            value_to_py_str(other).chars().take(2000).collect()
        }
        _ => String::new(),
    }
}

fn export_format_tool_rounds(rounds: &[Value], include_details: bool) -> String {
    if rounds.is_empty() {
        return String::new();
    }
    let mut parts = vec!["\n  Tool Calls:".to_owned()];
    for (j, rnd_val) in rounds.iter().enumerate() {
        let Some(rnd) = rnd_val.as_object() else {
            continue;
        };
        let tool_name = rnd
            .get("toolName")
            .or_else(|| rnd.get("tool_name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let status = rnd.get("status").and_then(Value::as_str).unwrap_or("done");
        let mut call_desc = format!("    {}. {tool_name}", j + 1);
        if let Some(q) = rnd
            .get("query")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            call_desc.push_str(&format!("({})", export_truncate(q, 120)));
        }
        call_desc.push_str(&format!("  [{status}]"));
        parts.push(call_desc);

        if include_details {
            if let Some(args) = rnd
                .get("args")
                .or_else(|| rnd.get("arguments"))
                .and_then(Value::as_object)
            {
                for (key, val) in args {
                    let mut val_str = value_to_py_str(val);
                    if val_str.chars().count() > 500 {
                        let p: String = val_str.chars().take(500).collect();
                        val_str = format!("{p}...");
                    }
                    parts.push(format!("       {key}: {val_str}"));
                }
            }
            if let Some(results) = rnd.get("results").or_else(|| rnd.get("result")) {
                match results {
                    Value::Array(arr) => {
                        for res in arr {
                            let res_text = export_extract_result_text(res);
                            if !res_text.is_empty() {
                                let len = res_text.chars().count();
                                let formatted = if len > 3000 {
                                    let p: String = res_text.chars().take(3000).collect();
                                    format!("{p}\n       ... [result truncated, {len} chars total]")
                                } else {
                                    res_text
                                };
                                parts.push(format!("       → {formatted}"));
                            }
                        }
                    }
                    Value::String(s) if !s.is_empty() => {
                        let formatted = if s.chars().count() > 3000 {
                            let p: String = s.chars().take(3000).collect();
                            format!("{p}\n       ... [result truncated]")
                        } else {
                            s.clone()
                        };
                        parts.push(format!("       → {formatted}"));
                    }
                    _ => {}
                }
            }
        }
    }
    parts.join("\n")
}

fn render_export_markdown(conv_id: &str, messages: &[Value], include_tool_details: bool) -> String {
    let mut lines: Vec<String> = vec![
        format!("# {conv_id}"),
        String::new(),
        format!(
            "_Exported from Tofu · conversation `{conv_id}` · {} message(s)._",
            messages.len()
        ),
        String::new(),
    ];
    for (index, msg_val) in messages.iter().enumerate() {
        let Some(message) = msg_val.as_object() else {
            continue;
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let content = message.get("content").unwrap_or(&Value::Null);
        if role == "user" {
            lines.push(format!("## User Message #{}", index + 1));
            lines.push(String::new());
            let text = export_extract_text(content);
            if !text.is_empty() {
                lines.push(text);
                lines.push(String::new());
            }
            if let Some(imgs) = message
                .get("images")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                lines.push(format!("_[Contains {} image(s)]_", imgs.len()));
                lines.push(String::new());
            }
            if let Some(atts) = message.get("attachments").and_then(Value::as_array) {
                for att in atts {
                    if let Some(a) = att.as_object() {
                        lines.push(format!(
                            "_[Attachment: {} ({}, {})]_",
                            a.get("name").and_then(Value::as_str).unwrap_or("unknown"),
                            a.get("kind").and_then(Value::as_str).unwrap_or("media"),
                            a.get("status").and_then(Value::as_str).unwrap_or("unknown"),
                        ));
                        lines.push(String::new());
                    }
                }
            }
            if let Some(pdfs) = message.get("pdfTexts").and_then(Value::as_array) {
                for pdf in pdfs {
                    let Some(p) = pdf.as_object() else {
                        continue;
                    };
                    if p.get("kind").and_then(Value::as_str) == Some("archive") {
                        lines.push(format!(
                            "_[Archive: {}]_",
                            p.get("name").and_then(Value::as_str).unwrap_or("unknown")
                        ));
                        lines.push(String::new());
                        continue;
                    }
                    let pages = p
                        .get("pages")
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_owned());
                    lines.push(format!(
                        "_[PDF: {} — {pages} pages]_",
                        p.get("name").and_then(Value::as_str).unwrap_or("unknown"),
                    ));
                    lines.push(String::new());
                    if include_tool_details {
                        if let Some(pt) = p
                            .get("text")
                            .filter(|v| json_val_truthy(Some(v)))
                            .map(value_to_py_str)
                        {
                            lines.push("```text".to_owned());
                            lines.push(pt);
                            lines.push("```".to_owned());
                            lines.push(String::new());
                        }
                    }
                }
            }
        } else if role == "assistant" {
            lines.push(format!("## Assistant Response #{}", index + 1));
            lines.push(String::new());
            if json_val_truthy(Some(content)) {
                lines.push(value_to_py_str(content));
                lines.push(String::new());
            }
            if include_tool_details {
                if let Some(th) = message
                    .get("thinking")
                    .filter(|v| json_val_truthy(Some(v)))
                    .map(value_to_py_str)
                {
                    lines.push("<details><summary>Thinking</summary>".to_owned());
                    lines.push(String::new());
                    lines.push(th);
                    lines.push(String::new());
                    lines.push("</details>".to_owned());
                    lines.push(String::new());
                }
            }
            if let Some(rounds) = message
                .get("toolRounds")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                lines.push(export_format_tool_rounds(rounds, include_tool_details));
                lines.push(String::new());
            }
        } else {
            let titled = crate::routes::memory::py_title_case(role);
            lines.push(format!("## {titled} Message #{}", index + 1));
            lines.push(String::new());
            let text = export_extract_text(content);
            if !text.is_empty() {
                lines.push(text);
                lines.push(String::new());
            }
        }
        lines.push("---".to_owned());
        lines.push(String::new());
    }
    let joined = lines.join("\n");
    format!("{}\n", joined.trim_end())
}

#[allow(clippy::too_many_arguments)]
async fn handle_export_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !principal.is_some_and(|p| p.has_scope("conversations")) {
        return v4_forbidden(
            method,
            "Missing required scope: conversations",
            path,
            request_id,
        );
    }
    let params = parse_query_multi(query);
    let include_details = !matches!(
        query_first(&params, "include_tool_details")
            .unwrap_or("1")
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no"
    );
    let format_raw = query_first(&params, "format")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("text")
        .to_ascii_lowercase();
    if format_raw != "text" && format_raw != "markdown" {
        return v4_bad_request(
            method,
            "format must be one of text, markdown",
            path,
            request_id,
        );
    }
    if format_raw == "text" {
        return match reference_export::render(routes, user_id, conv_id, include_details).await {
            Ok(Some(text)) => {
                v4_conditional_read_response(method, headers, &json!({"text": text}), request_id)
            }
            Ok(None) => v4_not_found(method, "Conversation not found", path, request_id),
            Err(err) if err.code == "database_conflict" => v4_conflict(
                method,
                "conversation_changed_during_export",
                path,
                request_id,
            ),
            Err(err) => v4_storage_problem(method, &err, path, request_id, false),
        };
    }
    let document = match get_document(routes, conv_id, user_id, 0, None).await {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            return v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            );
        }
        Err(err) if err.code == "database_conflict" => {
            return v4_conflict(
                method,
                "conversation_changed_during_export",
                path,
                request_id,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, true),
    };
    let messages = document
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let md = render_export_markdown(conv_id, &messages, include_details);
    let bytes = md.into_bytes();
    let len = bytes.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{conv_id}.md\"")) {
        resp.headers_mut()
            .insert(http::header::CONTENT_DISPOSITION, cd);
    }
    if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(http::header::CONTENT_LENGTH, cl);
    }
    resp
}

// ── 6-8. Turn Tool Results, Turn Images, Turn Tool Effects ────────────

fn parse_turn_projection_fence(
    conv_id: &str,
    turn_id: &str,
    params: &BTreeMap<String, Vec<String>>,
    label: &str,
) -> Result<(i64, String), (String, Option<&'static str>)> {
    if conv_id.is_empty()
        || conv_id.chars().count() > 256
        || turn_id.is_empty()
        || turn_id.chars().count() > 128
    {
        return Err((format!("Invalid {label} identity"), None));
    }
    let rev_vals = params.get("projectionRevision");
    let Some([rev_raw]) = rev_vals.map(Vec::as_slice) else {
        return Err((
            format!("A {label} projectionRevision is required"),
            Some("projectionRevision"),
        ));
    };
    let Ok(rev) = rev_raw.parse::<i64>() else {
        return Err((
            format!("Invalid {label} projectionRevision"),
            Some("projectionRevision"),
        ));
    };
    if rev < 1 {
        return Err((
            format!("Invalid {label} projectionRevision"),
            Some("projectionRevision"),
        ));
    }
    let scope_vals = params.get("ownerScope");
    let Some([scope_raw]) = scope_vals.map(Vec::as_slice) else {
        return Err((
            format!("A valid {label} ownerScope is required"),
            Some("ownerScope"),
        ));
    };
    if !is_lower_hex_of_len(scope_raw, 24) {
        return Err((
            format!("A valid {label} ownerScope is required"),
            Some("ownerScope"),
        ));
    }
    Ok((rev, scope_raw.clone()))
}

fn zero_exit_code(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Number(n)) => n.as_i64() == Some(0) && !n.is_f64(),
        Some(Value::String(s)) => s == "0",
        _ => false,
    }
}

fn is_safe_command_round(round_record: &Map<String, Value>) -> bool {
    let Some(results) = round_record.get("results").and_then(Value::as_array) else {
        return false;
    };
    if results.is_empty() {
        return false;
    }
    if let Some(args) = round_record.get("toolArgs").and_then(Value::as_object) {
        if json_val_truthy(args.get("background")) {
            return false;
        }
    }
    if let Some(content) = round_record.get("toolContent").and_then(Value::as_str) {
        let total = content.chars().count();
        let tail: String = if total > 2048 {
            content.chars().skip(total - 2048).collect()
        } else {
            content.to_owned()
        };
        if tail.contains("[Command timed out]") || tail.contains("[Command interrupted by") {
            return false;
        }
    }
    let check_obj = |obj: &Map<String, Value>| -> bool {
        if UNSAFE_TOOL_FLAGS
            .iter()
            .any(|k| json_val_truthy(obj.get(*k)))
        {
            return false;
        }
        if let Some(st) = obj.get("status").and_then(Value::as_str) {
            if UNSAFE_TOOL_STATUSES.contains(&st) {
                return false;
            }
        }
        true
    };
    if !check_obj(round_record) {
        return false;
    }
    for item in results {
        let Some(obj) = item.as_object() else {
            return false;
        };
        if let Some(output) = obj.get("output") {
            if !output.is_string() {
                return false;
            }
        }
        if !check_obj(obj) || !zero_exit_code(obj.get("exitCode")) {
            return false;
        }
    }
    true
}

fn is_supported_lazy_tool(round_record: &Map<String, Value>) -> bool {
    let name = round_record
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("");
    LAZY_READ_TOOLS.contains(&name)
        || (COMMAND_TOOLS.contains(&name) && is_safe_command_round(round_record))
}

#[allow(clippy::too_many_arguments)]
async fn handle_turn_tool_result(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    round_index: i64,
    method: &Method,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        );
    };
    if !(0..=i32::MAX as i64).contains(&round_index) {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid tool result round index",
            Some("roundIndex"),
            request_id,
        );
    }
    let params = parse_query_multi(query);
    let (revision, supplied_scope) =
        match parse_turn_projection_fence(conv_id, turn_id, &params, "tool result") {
            Ok(v) => v,
            Err((msg, field)) => {
                return native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    &msg,
                    field,
                    request_id,
                );
            }
        };
    let expected_scope = turn_image_owner_scope(user_id, conv_id);
    if !const_time_eq(supplied_scope.as_bytes(), expected_scope.as_bytes()) {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation tool result not found",
            None,
            request_id,
        );
    }
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));
    let stored = match routes.query("turn.get", payload).await {
        Ok(val) => val,
        Err(err) => {
            return native_storage_error_response(
                method,
                &err,
                "conversation.sync.tool_result",
                request_id,
            );
        }
    };
    let Some(turn_obj) = stored.as_object() else {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation tool result not found",
            None,
            request_id,
        );
    };
    let current_revision = turn_obj
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if current_revision != revision {
        let mut body = Map::new();
        body.insert("ok".to_owned(), Value::Bool(false));
        body.insert(
            "error".to_owned(),
            Value::String("tool_result_stale".to_owned()),
        );
        body.insert(
            "currentProjectionRevision".to_owned(),
            Value::from(current_revision),
        );
        if !request_id.is_empty() {
            body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        return json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[]);
    }
    let rounds = turn_obj
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("toolRounds"))
        .and_then(Value::as_array);
    let valid_turn = turn_obj.get("conversationId").and_then(Value::as_str) == Some(conv_id)
        && turn_obj.get("turnId").and_then(Value::as_str) == Some(turn_id)
        && turn_obj.get("status").and_then(Value::as_str) == Some("completed");
    let Some(round_record) = rounds
        .filter(|_| valid_turn)
        .and_then(|arr| arr.get(round_index as usize))
        .and_then(Value::as_object)
    else {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation tool result not found",
            None,
            request_id,
        );
    };
    let call_id = round_record
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let content = round_record.get("toolContent").and_then(Value::as_str);
    if round_record.get("status").and_then(Value::as_str) != Some("done")
        || !is_supported_lazy_tool(round_record)
        || content.is_none()
        || call_id.is_empty()
    {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation tool result not found",
            None,
            request_id,
        );
    }
    let mut out = Map::new();
    out.insert("ok".to_owned(), Value::Bool(true));
    out.insert(
        "contract".to_owned(),
        Value::String("tofu.conversation-sync.tool-result/v1".to_owned()),
    );
    out.insert(
        "conversationId".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    out.insert("turnId".to_owned(), Value::String(turn_id.to_owned()));
    out.insert("toolCallId".to_owned(), Value::String(call_id.to_owned()));
    out.insert("roundIndex".to_owned(), Value::from(round_index));
    out.insert(
        "projectionRevision".to_owned(),
        Value::from(current_revision),
    );
    out.insert(
        "toolContent".to_owned(),
        Value::String(content.unwrap_or("").to_owned()),
    );
    let tool_name = round_record
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("");
    if COMMAND_TOOLS.contains(&tool_name) {
        if let Some(results) = round_record.get("results") {
            out.insert("results".to_owned(), results.clone());
        }
    }
    let bytes = serde_json::to_vec(&Value::Object(out)).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(
        method,
        StatusCode::OK,
        bytes,
        Some("private, no-store"),
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_turn_image(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    image_index: i64,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        );
    };
    if !(0..MAX_TURN_IMAGES).contains(&image_index) {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid conversation Turn image identity",
            Some("imageIndex"),
            request_id,
        );
    }
    let params = parse_query_multi(query);
    let (revision, supplied_scope) =
        match parse_turn_projection_fence(conv_id, turn_id, &params, "Turn image") {
            Ok(v) => v,
            Err((msg, field)) => {
                return native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    &msg,
                    field,
                    request_id,
                );
            }
        };
    let expected_scope = turn_image_owner_scope(user_id, conv_id);
    if !const_time_eq(supplied_scope.as_bytes(), expected_scope.as_bytes()) {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn image not found",
            None,
            request_id,
        );
    }
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));
    payload.insert("projection_revision".to_owned(), Value::from(revision));
    payload.insert("image_index".to_owned(), Value::from(image_index));

    let stored = match routes.query("turn.image.get", payload).await {
        Ok(val) => val,
        Err(err) => {
            return native_storage_error_response(
                method,
                &err,
                "conversation.sync.turn_image",
                request_id,
            );
        }
    };
    let Some(obj) = stored.as_object() else {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn image not found",
            None,
            request_id,
        );
    };
    if obj.get("stale") == Some(&Value::Bool(true)) {
        let cur_rev = obj
            .get("projectionRevision")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut body = Map::new();
        body.insert("ok".to_owned(), Value::Bool(false));
        body.insert(
            "error".to_owned(),
            Value::String("turn_image_stale".to_owned()),
        );
        body.insert("currentProjectionRevision".to_owned(), Value::from(cur_rev));
        if !request_id.is_empty() {
            body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        return json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[]);
    }
    let Some(b64) = obj.get("base64").and_then(Value::as_str) else {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn image not found",
            None,
            request_id,
        );
    };
    if b64.is_empty() || b64.chars().count() > MAX_TURN_IMAGE_ENCODED_CHARS {
        return native_error_response(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Turn image exceeds its byte budget",
            None,
            request_id,
        );
    }
    let Some(raw) = decode_standard_base64(b64) else {
        return native_error_response(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Turn image base64 is corrupt",
            None,
            request_id,
        );
    };
    if raw.is_empty() || raw.len() > MAX_TURN_IMAGE_BYTES {
        return native_error_response(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Turn image exceeds its byte budget",
            None,
            request_id,
        );
    }
    let Some(media_type) = sniff_image_mime(&raw) else {
        return native_error_response(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Turn image has an unsupported binary format",
            None,
            request_id,
        );
    };
    let digest = hex::encode(Sha256::digest(&raw));
    let mut resp = if if_none_match_matches(headers, &digest, false) {
        let mut r = Response::new(full_body(Bytes::new()));
        *r.status_mut() = StatusCode::NOT_MODIFIED;
        r
    } else {
        let len = raw.len();
        let body = if *method == Method::HEAD {
            full_body(Bytes::new())
        } else {
            full_body(Bytes::from(raw))
        };
        let mut r = Response::new(body);
        *r.status_mut() = StatusCode::OK;
        r.headers_mut().insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static(media_type),
        );
        if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
            r.headers_mut().insert(http::header::CONTENT_LENGTH, cl);
        }
        r
    };
    if let Ok(ev) = HeaderValue::from_str(&format!("\"{digest}\"")) {
        resp.headers_mut().insert(ETAG, ev);
    }
    resp.headers_mut().insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    resp
}

#[allow(clippy::too_many_arguments)]
async fn handle_turn_tool_effect(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    operation_id: &str,
    method: &Method,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(user_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        ));
    };
    if conv_id.is_empty()
        || conv_id.chars().count() > 256
        || turn_id.is_empty()
        || turn_id.chars().count() > 128
        || !is_lower_hex_of_len(operation_id, 32)
    {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid tool occurrence identity",
            None,
            request_id,
        ));
    }
    let params = parse_query_multi(query);
    let Some([scope_raw]) = params.get("ownerScope").map(Vec::as_slice) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "A valid tool effect ownerScope is required",
            None,
            request_id,
        ));
    };
    if !is_lower_hex_of_len(scope_raw, 24) {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "A valid tool effect ownerScope is required",
            None,
            request_id,
        ));
    }
    let expected_scope = turn_image_owner_scope(user_id, conv_id);
    if !const_time_eq(scope_raw.as_bytes(), expected_scope.as_bytes()) {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Tool occurrence not found",
            None,
            request_id,
        ));
    }
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));
    let stored = match routes.query("turn.get", payload).await {
        Ok(val) => val,
        Err(err) => {
            return Some(native_storage_error_response(
                method,
                &err,
                "conversation.sync.tool_effect",
                request_id,
            ));
        }
    };
    let Some(turn_obj) = stored.as_object() else {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Tool occurrence not found",
            None,
            request_id,
        ));
    };
    let empty_vec = Vec::new();
    let rows = turn_obj
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("toolRounds"))
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let matches: Vec<&Map<String, Value>> = rows
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| {
            row.get("executionEffect")
                .and_then(Value::as_object)
                .and_then(|e| e.get("operationId"))
                .and_then(Value::as_str)
                == Some(operation_id)
        })
        .collect();
    if matches.is_empty() {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Tool occurrence not found",
            None,
            request_id,
        ));
    }
    let (outcome, reason) = if matches.len() != 1 {
        ("unknown", "evidence_conflict")
    } else {
        let row = matches[0];
        let effect = row.get("executionEffect").and_then(Value::as_object)?;
        let reference = effect.get("reconciliation").and_then(Value::as_object);
        if effect.get("scope").and_then(Value::as_str) != Some("attempt")
            || row.get("toolName").and_then(Value::as_str) != Some("write_file")
            || reference.is_none()
        {
            ("unknown", "unsupported")
        } else {
            let ref_obj = reference?;
            if row.get("taskId") != ref_obj.get("taskId") {
                ("unknown", "evidence_conflict")
            } else {
                // Prepared filesystem write inspection stays in Python (`inspect_prepared_write`).
                return None;
            }
        }
    };
    let env = json!({
        "ok": true,
        "contract": "tofu.conversation-sync.tool-effect-inspection/v1",
        "conversationId": conv_id,
        "turnId": turn_id,
        "operationId": operation_id,
        "outcome": outcome,
        "reason": reason,
    });
    let bytes = serde_json::to_vec(&env).unwrap_or_else(|_| b"{}".to_vec());
    Some(json_bytes_response(
        method,
        StatusCode::OK,
        bytes,
        Some("private, no-store"),
        &[],
    ))
}

// ── 9-11. Turn Perception, Turn Update (PATCH), Append Settled Turn ───

fn is_valid_perception_observation_id(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'~' | b'-'))
}

fn validate_record_perception_request(parsed: &Map<String, Value>) -> Vec<String> {
    const ALLOWED: &[&str] = &[
        "attemptId",
        "clientDroppedBefore",
        "clientId",
        "detailKey",
        "durationMs",
        "generation",
        "healthState",
        "kind",
        "observationId",
        "observedAt",
        "paintedAt",
        "phase",
        "projectionRevision",
        "reason",
        "receivedAt",
        "retryCount",
        "serverEmittedAt",
        "visibility",
    ];
    let mut violations: Vec<String> = Vec::new();
    for req in ["observationId", "attemptId", "kind", "clientId"] {
        if !parsed.contains_key(req) {
            violations.push(format!("$.{req}: required"));
        }
    }
    for key in parsed.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            violations.push(format!("$.{key}: undeclared field"));
        }
    }
    let mut check_str = |field: &str, min_len: Option<usize>, max_len: usize, pattern_obs: bool| {
        let Some(v) = parsed.get(field) else {
            return;
        };
        let Some(s) = v.as_str() else {
            violations.push(format!("$.{field}: expected string"));
            return;
        };
        let len = s.chars().count();
        if let Some(min) = min_len {
            if len < min {
                violations.push(format!("$.{field}: string is too short"));
            }
        }
        if len > max_len {
            violations.push(format!("$.{field}: string is too long"));
        }
        if pattern_obs && !s.is_empty() && !is_valid_perception_observation_id(s) {
            violations.push(format!(
                "$.{field}: string does not match the declared pattern"
            ));
        }
    };
    check_str("observationId", Some(1), 160, true);
    check_str("attemptId", Some(1), 128, false);
    check_str("clientId", Some(1), 64, false);
    check_str("detailKey", None, 160, false);
    check_str("phase", None, 80, false);
    check_str("reason", None, 160, false);

    let mut check_enum = |field: &str, allowed: &[&str]| {
        let Some(v) = parsed.get(field) else {
            return;
        };
        let Some(s) = v.as_str() else {
            violations.push(format!("$.{field}: expected string"));
            return;
        };
        if !allowed.contains(&s) {
            violations.push(format!(
                "$.{field}: value is outside the declared vocabulary"
            ));
        }
    };
    check_enum(
        "kind",
        &[
            "phase_painted",
            "terminal_painted",
            "transport_degraded",
            "transport_recovered",
        ],
    );
    check_enum("visibility", &["visible", "hidden"]);
    check_enum(
        "healthState",
        &[
            "idle",
            "connecting",
            "live",
            "recovering",
            "degraded",
            "offline",
            "closed",
        ],
    );

    let mut check_int = |field: &str, max: i64| {
        let Some(v) = parsed.get(field) else {
            return;
        };
        let Some(n) = crate::routes::is_strict_int(v) else {
            violations.push(format!("$.{field}: expected integer"));
            return;
        };
        if n < 0 {
            violations.push(format!("$.{field}: number is below minimum"));
        } else if n > max {
            violations.push(format!("$.{field}: number is above maximum"));
        }
    };
    for f in ["clientDroppedBefore", "generation", "retryCount"] {
        check_int(f, 2_147_483_647);
    }
    for f in [
        "durationMs",
        "observedAt",
        "paintedAt",
        "projectionRevision",
        "receivedAt",
        "serverEmittedAt",
    ] {
        check_int(f, 9_007_199_254_740_991);
    }
    violations
}

#[allow(clippy::too_many_arguments)]
async fn handle_record_perception_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
    };
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(m) => m,
        Err(detail) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            );
        }
    };
    let violations = validate_record_perception_request(&parsed);
    if !violations.is_empty() {
        let summary = format!(
            "RecordPerceptionRequest contract violation: {}",
            violations
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        );
        let mut err_body = Map::new();
        err_body.insert("error".to_owned(), Value::String(summary));
        err_body.insert("ok".to_owned(), Value::Bool(false));
        if !request_id.is_empty() {
            err_body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        err_body.insert(
            "violations".to_owned(),
            Value::Array(violations.into_iter().map(Value::String).collect()),
        );
        let mut bytes =
            serde_json::to_vec(&Value::Object(err_body)).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        return json_bytes_response(method, StatusCode::BAD_REQUEST, bytes, None, &[]);
    }
    let observation_id = parsed
        .get("observationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempt_id = parsed
        .get("attemptId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let material = format!("{owner_id}\0{attempt_id}\0{observation_id}");
    let receipt_id = sha256_hex_bytes(material.as_bytes());
    let cmd_id = format!("turn-perception:{owner_id}:{receipt_id}");

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("attempt_id".to_owned(), Value::String(attempt_id));
    payload.insert("observation".to_owned(), Value::Object(parsed));

    let mut result = match routes
        .command("turn.perception.record", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return native_turn_command_error(method, &err, "turn.perception.record", request_id);
        }
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    raw_v3_ok(method, &result)
}

fn without_client_plan_authority(
    projection: &Map<String, Value>,
    allow_proposed_plan: bool,
) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in projection {
        if RESERVED_EXECUTION_FIELDS.contains(&k.as_str()) {
            continue;
        }
        if k == "planExecution" || (!allow_proposed_plan && k == "proposedPlan") {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn handle_update_turn_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        ));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["expectedProjectionRevision", "projection"]),
    ) {
        Ok(m) => m,
        Err(detail) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            ));
        }
    };
    let Some(expected) = parsed
        .get("expectedProjectionRevision")
        .and_then(crate::routes::is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "expectedProjectionRevision required",
            Some("expectedProjectionRevision"),
            request_id,
        ));
    };
    let Some(raw_proj) = parsed.get("projection").and_then(Value::as_object) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "projection object required",
            Some("projection"),
            request_id,
        ));
    };

    // Fetch current turn to check steer/browser/plan fields.
    let mut get_payload = Map::new();
    get_payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    get_payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let current = match routes.query("turn.get", get_payload).await {
        Ok(val) => val,
        Err(err) => {
            return Some(native_turn_command_error(
                method,
                &err,
                "turn.patch",
                request_id,
            ));
        }
    };
    let Some(cur_obj) = current.as_object() else {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn not found",
            None,
            request_id,
        ));
    };
    let cur_proj = cur_obj.get("projection").and_then(Value::as_object);
    if let Some(cp) = cur_proj {
        // Fall through if current turn holds committed steers, browser evidence,
        // or server-owned plan fields that need Python's specialized merger.
        if cp.contains_key("_userSteerInjects")
            || cp.contains_key("proposedPlan")
            || cp.contains_key("planExecution")
            || cp.contains_key("toolRounds")
        {
            return None;
        }
    }
    let safe_proj = without_client_plan_authority(raw_proj, false);
    if safe_proj.contains_key("toolRounds") || safe_proj.contains_key("_userSteerInjects") {
        return None;
    }

    let actor = cur_obj
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("assistant");
    let status = cur_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let mut probe_turn = json!({
        "actor": actor,
        "status": status,
        "projection": Value::Object(safe_proj),
    });
    if !normalize_public_turn(&mut probe_turn) {
        return None;
    }
    let normalized_proj = probe_turn
        .get("projection")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("projection".to_owned(), normalized_proj);
    payload.insert(
        "expected_projection_revision".to_owned(),
        Value::from(expected),
    );
    payload.insert("preserve_activity".to_owned(), Value::Bool(false));
    let cmd_id = format!("turn-projection:{turn_id}:{expected}");

    let mut result = match routes
        .command("turn.projection.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return Some(native_turn_command_error(
                method,
                &err,
                "turn.patch",
                request_id,
            ));
        }
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    Some(raw_v3_ok(method, &result))
}

#[allow(clippy::too_many_arguments)]
async fn handle_append_settled_turn_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        ));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "commandId",
            "actor",
            "projection",
            "settlement",
            "conversation",
            "kind",
            "status",
            "createdAt",
            "laneId",
            "runId",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            ));
        }
    };
    let Some(command_id) = parsed
        .get("commandId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "commandId required",
            Some("commandId"),
            request_id,
        ));
    };
    let Some(actor) = parsed.get("actor").and_then(Value::as_str).filter(|s| {
        matches!(
            *s,
            "human" | "assistant" | "planner" | "critic" | "virtual_user"
        )
    }) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "actor required",
            Some("actor"),
            request_id,
        ));
    };
    let Some(raw_proj) = parsed.get("projection").and_then(Value::as_object) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "projection object required",
            Some("projection"),
            request_id,
        ));
    };
    let status = parsed
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("completed");
    if !matches!(status, "completed" | "interrupted" | "truncated" | "failed") {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid turn status",
            Some("status"),
            request_id,
        ));
    }
    let kind = parsed
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("ingested");
    let lane_id = parsed
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let run_id = parsed.get("runId").and_then(Value::as_str).unwrap_or("");
    let settlement = match parsed.get("settlement") {
        None | Some(Value::Null) => json!({
            "outcome": status,
            "cause": "ingested",
            "resumeOptions": [],
        }),
        Some(Value::Object(m)) => Value::Object(m.clone()),
        Some(_) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "settlement object required",
                Some("settlement"),
                request_id,
            ));
        }
    };
    let conv_defaults = match parsed.get("conversation") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(m)) => {
            let mut copy = m.clone();
            if let Some(s) = copy.get("settings") {
                copy.insert("settings".to_owned(), public_settings(Some(s), false));
            }
            Value::Object(copy)
        }
        Some(_) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "conversation object required",
                Some("conversation"),
                request_id,
            ));
        }
    };
    let safe_proj =
        without_client_plan_authority(raw_proj, matches!(actor, "assistant" | "planner"));
    let mut probe_turn = json!({
        "actor": actor,
        "status": status,
        "projection": Value::Object(safe_proj),
    });
    if !normalize_public_turn(&mut probe_turn) {
        return None;
    }
    let normalized_proj = probe_turn
        .get("projection")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "command_id".to_owned(),
        Value::String(command_id.to_owned()),
    );
    payload.insert("actor".to_owned(), Value::String(actor.to_owned()));
    payload.insert("projection".to_owned(), normalized_proj);
    payload.insert("kind".to_owned(), Value::String(kind.to_owned()));
    payload.insert("status".to_owned(), Value::String(status.to_owned()));
    payload.insert("lane_id".to_owned(), Value::String(lane_id.to_owned()));
    payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    payload.insert("conversation_defaults".to_owned(), conv_defaults);
    payload.insert("settlement".to_owned(), settlement);
    if let Some(ca) = parsed
        .get("createdAt")
        .and_then(crate::routes::is_strict_int)
    {
        payload.insert("created_at".to_owned(), Value::from(ca));
    }

    let mut result = match routes
        .command("turn.append_settled", payload, Some(command_id.to_owned()))
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return Some(native_turn_command_error(
                method,
                &err,
                "turn.append_settled",
                request_id,
            ));
        }
    };
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "conversationId".to_owned(),
            Value::String(conv_id.to_owned()),
        );
    }
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    Some(raw_v3_ok(method, &result))
}

// ── 12. GET /api/v4/conversations/{id}/sync ───────────────────────────

fn parse_window_uint(
    params: &BTreeMap<String, Vec<String>>,
    name: &'static str,
    min: i64,
    max: i64,
) -> Result<i64, (String, &'static str)> {
    let Some(vals) = params.get(name) else {
        return Ok(0);
    };
    let [single] = vals.as_slice() else {
        return Err((format!("Invalid conversation {name}"), name));
    };
    if single.is_empty() || !single.bytes().all(|b| b.is_ascii_digit()) {
        return Err((format!("Invalid conversation {name}"), name));
    }
    let Ok(v) = single.parse::<i64>() else {
        return Err((format!("Invalid conversation {name}"), name));
    };
    if !(min..=max).contains(&v) {
        return Err((format!("Invalid conversation {name}"), name));
    }
    Ok(v)
}

async fn handle_sync_snapshot(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(user_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        ));
    };
    let params = parse_query_multi(query);
    let segment_payload = match params.get("segmentPayload").map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([s]) if s == "full" || s == "refs" => s.as_str(),
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation segment payload",
                Some("segmentPayload"),
                request_id,
            ));
        }
    };
    let tool_payload = match params.get("toolPayload").map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([s]) if s == "full" || (s == "lazy" && segment_payload == "refs") => s.as_str(),
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation tool payload",
                Some("toolPayload"),
                request_id,
            ));
        }
    };
    let provider_replay = match params.get("providerReplayPayload").map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([s]) if s == "full" || (s == "none" && segment_payload == "refs") => s.as_str(),
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation provider replay payload",
                Some("providerReplayPayload"),
                request_id,
            ));
        }
    };
    let turn_limit: Option<i64> = match params.get("turnWindow").map(Vec::as_slice) {
        None | Some([]) => {
            if params.get("windowLimit").is_some_and(|v| !v.is_empty()) {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "windowLimit requires a bounded conversation tail",
                    Some("windowLimit"),
                    request_id,
                ));
            }
            None
        }
        Some([tw]) if tw == "full" => {
            let wl = match parse_window_uint(&params, "windowLimit", 1, 96) {
                Ok(v) => v,
                Err((msg, field)) => {
                    return Some(native_error_response(
                        method,
                        StatusCode::BAD_REQUEST,
                        &msg,
                        Some(field),
                        request_id,
                    ));
                }
            };
            if wl > 0 {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "windowLimit requires a bounded conversation tail",
                    Some("windowLimit"),
                    request_id,
                ));
            }
            None
        }
        Some([tw]) if tw == "tail-96" => {
            let wl = match parse_window_uint(&params, "windowLimit", 1, 96) {
                Ok(v) => v,
                Err((msg, field)) => {
                    return Some(native_error_response(
                        method,
                        StatusCode::BAD_REQUEST,
                        &msg,
                        Some(field),
                        request_id,
                    ));
                }
            };
            Some(if wl > 0 { wl } else { 96 })
        }
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation snapshot turn window",
                Some("turnWindow"),
                request_id,
            ));
        }
    };
    let max_projection_bytes =
        match parse_window_uint(&params, "windowBytes", WINDOW_BYTES_MIN, WINDOW_BYTES_MAX) {
            Ok(v) => v,
            Err((msg, field)) => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    &msg,
                    Some(field),
                    request_id,
                ));
            }
        };
    if max_projection_bytes > 0 && turn_limit.is_none() {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "windowBytes requires a bounded conversation tail",
            Some("windowBytes"),
            request_id,
        ));
    }
    let include_artifact_hint = match params.get("artifactHint").map(Vec::as_slice) {
        None | Some([]) => false,
        Some([v]) if v == "has-any" => true,
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation snapshot artifact hint",
                Some("artifactHint"),
                request_id,
            ));
        }
    };

    let read_start = std::time::Instant::now();
    let mut cur_limit = turn_limit;
    let stored = loop {
        let mut payload = Map::new();
        payload.insert(
            "conversation_id".to_owned(),
            Value::String(conv_id.to_owned()),
        );
        payload.insert("user_id".to_owned(), Value::from(user_id));
        if let Some(lim) = cur_limit {
            payload.insert("turn_limit".to_owned(), Value::from(lim));
        }
        if include_artifact_hint {
            payload.insert("include_artifact_hint".to_owned(), Value::Bool(true));
        }
        if max_projection_bytes > 0 {
            payload.insert(
                "max_projection_bytes".to_owned(),
                Value::from(max_projection_bytes),
            );
        }
        match routes.query("turn.sync.snapshot", payload).await {
            Ok(val) => break val,
            Err(err) if err.is_resource_bound_refusal() => {
                if let Some(lim) = cur_limit.filter(|&l| l > 1) {
                    cur_limit = Some((lim / 2).max(1));
                    continue;
                }
                return Some(native_storage_error_response(
                    method,
                    &err,
                    "conversation.sync.snapshot",
                    request_id,
                ));
            }
            Err(err) => {
                return Some(native_storage_error_response(
                    method,
                    &err,
                    "conversation.sync.snapshot",
                    request_id,
                ));
            }
        }
    };
    let read_ms = read_start.elapsed().as_secs_f64() * 1000.0;

    if stored.is_null() {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation not found",
            None,
            request_id,
        ));
    }
    let Some(obj) = stored.as_object() else {
        return Some(native_storage_error_response(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "Invalid conversation sync snapshot result",
                false,
                None,
                Some("turn.sync.snapshot".to_owned()),
            ),
            "conversation.sync.snapshot",
            request_id,
        ));
    };
    let sequence = obj.get("syncSequence").and_then(Value::as_i64).unwrap_or(0);
    let epoch = obj
        .get("authorityEpoch")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_lineage_value(epoch) {
        return Some(native_storage_error_response(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "turn.sync.snapshot result carries no replay lineage",
                false,
                None,
                Some("turn.sync.snapshot".to_owned()),
            ),
            "conversation.sync.snapshot",
            request_id,
        ));
    }
    let head_digest = match obj.get("headDigest") {
        Some(Value::Null) => String::new(),
        Some(Value::String(s)) if is_lineage_value(s) => s.clone(),
        _ => {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "turn.sync.snapshot result carries no replay lineage",
                    false,
                    None,
                    Some("turn.sync.snapshot".to_owned()),
                ),
                "conversation.sync.snapshot",
                request_id,
            ));
        }
    };
    let Ok(cursor) = encode_cursor(
        conv_id,
        user_id,
        &ReplayPosition {
            sequence,
            epoch: epoch.to_owned(),
            digest: head_digest,
        },
    ) else {
        return Some(native_storage_error_response(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "turn.sync.snapshot result carries no replay lineage",
                false,
                None,
                Some("turn.sync.snapshot".to_owned()),
            ),
            "conversation.sync.snapshot",
            request_id,
        ));
    };

    let mut turns = obj
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for turn in &mut turns {
        if let Some(tobj) = turn.as_object_mut() {
            let needs_pres = tobj
                .get("presentationId")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if needs_pres {
                let tid = tobj
                    .get("turnId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                tobj.insert("presentationId".to_owned(), Value::String(tid));
            }
        }
        adapt_turn_read(turn);
        if !normalize_public_turn(turn) && !snapshot_projection::normalize_legacy(turn) {
            return None;
        }
    }

    let settings = public_settings(obj.get("settings"), false);
    let mut env = Map::new();
    env.insert("ok".to_owned(), Value::Bool(true));
    env.insert(
        "contract".to_owned(),
        Value::String("tofu.conversation-sync.snapshot/v1".to_owned()),
    );
    env.insert(
        "scope".to_owned(),
        json!({
            "kind": "conversation",
            "ownerId": user_id,
            "threadId": conv_id,
        }),
    );
    env.insert(
        "conversationId".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    env.insert(
        "conversationRevision".to_owned(),
        Value::from(
            obj.get("conversationRevision")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        ),
    );
    env.insert("syncSeq".to_owned(), Value::from(sequence));
    env.insert("cursor".to_owned(), Value::String(cursor));
    env.insert(
        "serverBootId".to_owned(),
        Value::String(server_boot_id().to_owned()),
    );
    env.insert(
        "heartbeatIntervalMs".to_owned(),
        Value::from(SYNC_HEARTBEAT_INTERVAL_MS),
    );
    env.insert("settings".to_owned(), settings);
    env.insert("turns".to_owned(), Value::Array(turns));
    if segment_payload == "refs" {
        snapshot_projection::apply(
            &mut env,
            conv_id,
            &turn_image_owner_scope(user_id, conv_id),
            tool_payload == "lazy",
            provider_replay == "none",
        );
    }
    env.insert(
        "attempts".to_owned(),
        Value::Array(
            obj.get("attempts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    env.insert(
        "queueItems".to_owned(),
        Value::Array(
            obj.get("queueItems")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    env.insert("pushWithheld".to_owned(), Value::Bool(false));
    if let Some(Value::Object(phase)) = obj.get("activeAttemptPhase") {
        env.insert(
            "activeAttemptPhase".to_owned(),
            Value::Object(phase.clone()),
        );
    }
    if let Some(Value::Object(window)) = obj.get("turnWindow") {
        env.insert("turnWindow".to_owned(), Value::Object(window.clone()));
    }
    if include_artifact_hint {
        if let Some(Value::Bool(has_art)) = obj.get("hasArtifacts") {
            env.insert("hasArtifacts".to_owned(), Value::Bool(*has_art));
        }
    }

    let enc_start = std::time::Instant::now();
    let bytes = serde_json::to_vec(&Value::Object(env)).unwrap_or_else(|_| b"{}".to_vec());
    let encode_ms = enc_start.elapsed().as_secs_f64() * 1000.0;
    let mut extra = Vec::new();
    if let Ok(st) = HeaderValue::from_str(&format!(
        "snapshot;dur={read_ms:.2}, encode;dur={encode_ms:.2}"
    )) {
        extra.push((HeaderName::from_static("server-timing"), st));
    }
    Some(json_bytes_response(
        method,
        StatusCode::OK,
        bytes,
        None,
        &extra,
    ))
}

// ── 13-15. Chat Autopilot Arm/Disarm + Flow Trace ─────────────────────

async fn queue_has_goal_or_autopilot_items(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
) -> bool {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let Ok(Value::Array(rows)) = routes.query("queue.list", payload).await else {
        return false;
    };
    rows.iter().any(|row| {
        row.get("kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k.contains("autopilot") || k.contains("goal"))
    })
}

async fn handle_autopilot_arm(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["convId"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = py_truthy_str(parsed.get("convId")).trim().to_owned();
    if conv_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "convId is required",
            path,
            request_id,
        ));
    }
    if conversation_has_active_worker_job(routes, owner_id, &conv_id).await
        || queue_has_goal_or_autopilot_items(routes, owner_id, &conv_id).await
    {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), json!({"autopilotEnabled": true}));
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        &conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "Service unavailable",
                "goal_setting_unavailable",
                path,
                request_id,
            ));
        }
    };
    let applied = result.as_object().is_some_and(|obj| {
        obj.get("applied").and_then(Value::as_bool) == Some(true)
            && obj.get("missing").and_then(Value::as_bool) != Some(true)
    });
    if !applied {
        return Some(v4_not_found(
            method,
            "conversation_not_found",
            path,
            request_id,
        ));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "armed": true,
            "taskIds": [],
            "deferred": true,
            "continuationQueued": false,
            "queueId": Value::Null,
            "error": Value::Null,
            "markerAdded": false,
            "markerCleared": false,
            "settingPersisted": true,
            "modeEnabled": true,
        }),
        request_id,
    ))
}

async fn handle_autopilot_disarm(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["convId"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = py_truthy_str(parsed.get("convId")).trim().to_owned();
    if conv_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "convId is required",
            path,
            request_id,
        ));
    }
    if conversation_has_active_worker_job(routes, owner_id, &conv_id).await
        || queue_has_goal_or_autopilot_items(routes, owner_id, &conv_id).await
    {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), json!({"autopilotEnabled": false}));
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        &conv_id,
        headers,
        request_id,
    );
    let (setting_persisted, setting_error): (bool, Value) = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(v) => {
            let ok = v.as_object().is_some_and(|obj| {
                obj.get("applied").and_then(Value::as_bool) == Some(true)
                    && obj.get("missing").and_then(Value::as_bool) != Some(true)
            });
            if ok {
                (true, Value::Null)
            } else {
                (false, Value::String("conversation_not_found".to_owned()))
            }
        }
        Err(_) => (false, Value::String("goal_setting_unavailable".to_owned())),
    };
    let mode_enabled = if setting_persisted {
        Value::Bool(false)
    } else {
        Value::Null
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "disarmed": false,
            "markerCleared": false,
            "queuedContinuationsCleared": 0,
            "taskIds": [],
            "legacyConfigTaskIds": [],
            "settingPersisted": setting_persisted,
            "modeEnabled": mode_enabled,
            "error": setting_error,
        }),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_chat_flow_trace(
    routes: &NativeRoutes,
    task_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    // If an active durable worker job matches this task_id, fall through to Python's live registry.
    let mut active_payload = Map::new();
    active_payload.insert("user_id".to_owned(), Value::from(owner_id));
    active_payload.insert("task_kinds".to_owned(), json!([CONVERSATION_TASK_KIND]));
    if let Ok(Value::Array(rows)) = routes.query("worker_job.active.list", active_payload).await {
        if rows.iter().any(|row| {
            row.get("taskId").and_then(Value::as_str) == Some(task_id)
                || row.get("jobId").and_then(Value::as_str) == Some(task_id)
        }) {
            return None;
        }
    }
    let mut get_payload = Map::new();
    get_payload.insert(
        "namespace".to_owned(),
        Value::String("task_results".to_owned()),
    );
    get_payload.insert("key".to_owned(), Value::String(task_id.to_owned()));
    let record = match routes.query("record.get", get_payload).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(val) = record.get("value").and_then(Value::as_object) else {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    };
    let row_uid = val
        .get("user_id")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    if row_uid != owner_id {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }
    let Some(meta_raw) = val.get("metadata").filter(|v| json_val_truthy(Some(v))) else {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    };
    let meta = match meta_raw {
        Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({})),
        Value::Object(m) => Value::Object(m.clone()),
        _ => json!({}),
    };
    let flow_label = meta
        .get("flowLabel")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let trace = meta
        .get("flowTrace")
        .filter(|v| json_val_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "taskId": task_id,
            "flowLabel": flow_label,
            "trace": trace,
        }),
        request_id,
    ))
}

// ── Wave 6 Chat Control, Compaction & Turn Usage Recovery ─────────────

use super::execution::{MAX_HUMAN_GATE_REQUEST_ID_LENGTH, MAX_HUMAN_GATE_RESPONSE_LENGTH};

async fn handle_chat_stdin_response(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["eof", "input", "stdinId"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let stdin_id = match optional_str(
        &parsed,
        "stdinId",
        "",
        Some(MAX_HUMAN_GATE_REQUEST_ID_LENGTH),
    ) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let eof = match optional_bool(&parsed, "eof", false) {
        Ok(eof) => eof,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if let Some(raw_input) = parsed.get("input") {
        if !raw_input.is_null() {
            let Some(s) = raw_input.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "'input' must be a string",
                    path,
                    request_id,
                ));
            };
            if s.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH {
                return Some(v4_bad_request(
                    method,
                    &format!("'input' exceeds {MAX_HUMAN_GATE_RESPONSE_LENGTH} characters"),
                    path,
                    request_id,
                ));
            }
        }
    }
    if stdin_id.is_empty() {
        return Some(v4_bad_request(method, "No stdinId", path, request_id));
    }
    if let Some(execution) = routes.task_execution().cloned() {
        let line = (!eof).then(|| parsed.get("input").and_then(Value::as_str).unwrap_or("").to_owned());
        let result = tokio::task::spawn_blocking(move || {
            execution.answer_command_stdin(owner_id, &stdin_id, line.as_deref())
        }).await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(method, error.status, &error.code, &error.title, &error.detail, path, request_id),
            Err(_) => v4_problem_with_code(method, StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable", "The execution owner did not confirm stdin input.", path, request_id),
        });
    }
    if is_split_execution() || routes.has_execution_activity() {
        return None;
    }
    Some(v4_not_found(
        method,
        "Stdin request not found or expired",
        path,
        request_id,
    ))
}

async fn handle_chat_human_response(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["guidanceId", "response"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let guidance_id = match optional_str(
        &parsed,
        "guidanceId",
        "",
        Some(MAX_HUMAN_GATE_REQUEST_ID_LENGTH),
    ) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let response_text = match parsed.get("response") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => {
            if s.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH {
                return Some(v4_bad_request(
                    method,
                    &format!("'response' exceeds {MAX_HUMAN_GATE_RESPONSE_LENGTH} characters"),
                    path,
                    request_id,
                ));
            }
            s.clone()
        }
        _ => {
            return Some(v4_bad_request(
                method,
                "'response' must be a string",
                path,
                request_id,
            ));
        }
    };
    if guidance_id.is_empty() {
        return Some(v4_bad_request(method, "No guidanceId", path, request_id));
    }
    if response_text.trim().is_empty() {
        return Some(v4_bad_request(method, "No response text", path, request_id));
    }
    if let Some(execution) = routes.task_execution().cloned() {
        let result = tokio::task::spawn_blocking(move || {
            execution.answer_human_guidance(owner_id, &guidance_id, &response_text)
        }).await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(method, error.status, &error.code, &error.title, &error.detail, path, request_id),
            Err(_) => v4_problem_with_code(
                method, StatusCode::SERVICE_UNAVAILABLE, "execution_host_unavailable",
                "The execution owner did not confirm the guidance response.", path, request_id,
            ),
        });
    }
    if is_split_execution() || routes.has_execution_activity() {
        return None;
    }
    Some(v4_not_found(
        method,
        "Guidance request not found or expired",
        path,
        request_id,
    ))
}

async fn handle_chat_abort(
    routes: &NativeRoutes,
    task_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Some(execution) = routes.task_execution() {
        match execution.abort_task(owner_id, task_id) {
            Ok(data) => return Some(v4_json_response(method, StatusCode::OK, &data, request_id)),
            Err(error) if error.status == StatusCode::NOT_FOUND => {}
            Err(error) => {
                return Some(v4_problem(
                    method,
                    error.status,
                    &error.code,
                    &error.title,
                    &error.detail,
                    path,
                    request_id,
                ))
            }
        }
    }
    if is_split_execution() || routes.has_execution_activity() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("key".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("include_terminal_payload".to_owned(), Value::Bool(false));
    payload.insert("include_metadata".to_owned(), Value::Bool(false));
    match routes.query("task_results.replay_get", payload).await {
        Ok(Value::Object(obj)) => {
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if status == "running" || status == "pending" {
                return None;
            }
            Some(v4_not_found(method, "Not found", path, request_id))
        }
        Ok(_) => Some(v4_not_found(method, "Not found", path, request_id)),
        Err(_) => None,
    }
}

async fn handle_chat_interrupt_command(
    routes: &NativeRoutes,
    task_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Some(execution) = routes.task_execution().cloned() {
        let task_id = task_id.to_owned();
        let result = tokio::task::spawn_blocking(move || execution.interrupt_task_command(owner_id, &task_id)).await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(method, error.status, &error.code, &error.title, &error.detail, path, request_id),
            Err(_) => v4_problem_with_code(method, StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable", "The execution owner did not confirm the interrupt.", path, request_id),
        });
    }
    if is_split_execution() || routes.has_execution_activity() {
        return None;
    }
    Some(v4_not_found(method, "Not found", path, request_id))
}

async fn handle_chat_background_command(
    routes: &NativeRoutes,
    task_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        false,
        Some(&["roundNum", "toolCallId"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(round_num) = parsed.get("roundNum").and_then(is_strict_int) else {
        return Some(v4_bad_request(
            method,
            "'roundNum' must be an integer",
            path,
            request_id,
        ));
    };
    if round_num < 1 {
        return Some(v4_bad_request(
            method,
            "'roundNum' must be >= 1",
            path,
            request_id,
        ));
    }
    let tool_call_id = match parsed.get("toolCallId") {
        Some(Value::String(s)) if !s.trim().is_empty() && s.trim().chars().count() <= 256 => {
            s.trim()
        }
        Some(Value::String(s)) if s.trim().chars().count() > 256 => {
            return Some(v4_bad_request(
                method,
                "'toolCallId' exceeds 256 characters",
                path,
                request_id,
            ));
        }
        _ => {
            return Some(v4_bad_request(
                method,
                "'toolCallId' is required",
                path,
                request_id,
            ));
        }
    };
    let Ok(round_num) = u32::try_from(round_num) else {
        return Some(v4_bad_request(method, "'roundNum' exceeds supported range", path, request_id));
    };
    if let Some(execution) = routes.task_execution().cloned() {
        let task_id = task_id.to_owned();
        let tool_call_id = tool_call_id.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            execution.background_task_command(owner_id, &task_id, round_num, &tool_call_id)
        })
        .await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(method, error.status, &error.code, &error.title, &error.detail, path, request_id),
            Err(_) => v4_problem_with_code(method, StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable", "The execution owner did not confirm the command handoff.", path, request_id),
        });
    }
    if is_split_execution() || routes.has_execution_activity() {
        return None;
    }
    Some(v4_not_found(method, "Not found", path, request_id))
}

async fn handle_autopilot_kick(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["config", "convId"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = py_truthy_str(parsed.get("convId")).trim().to_owned();
    if conv_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "convId is required",
            path,
            request_id,
        ));
    }
    if is_split_execution()
        || routes.has_execution_activity()
        || conversation_has_active_worker_job(routes, owner_id, &conv_id).await
    {
        return None;
    }
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("include_messages".to_owned(), Value::Bool(true));
    let conv_val = match routes.query("conversation.get", conv_payload).await {
        Ok(v) => v,
        Err(_) => return None,
    };
    let Some(conv_obj) = conv_val.as_object() else {
        return Some(v4_conflict(
            method,
            "conversation_not_found",
            path,
            request_id,
        ));
    };
    let messages = conv_obj
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if messages.is_empty() {
        return Some(v4_conflict(method, "conversation_empty", path, request_id));
    }
    // Populated idle conversation creates a durable continuation turn and launches Flow/LLM.
    None
}

#[allow(clippy::too_many_arguments)]
async fn handle_compact_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !body.is_empty() {
        let Ok(raw_str) = std::str::from_utf8(body) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "invalid_json",
                path,
                request_id,
            ));
        };
        let Ok(parsed_val) = serde_json::from_str::<Value>(raw_str) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "invalid_json",
                path,
                request_id,
            ));
        };
        if !parsed_val.is_object() {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "invalid_body",
                path,
                request_id,
            ));
        }
    }
    let _ = headers;

    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv_val = match routes.query("conversation.get", conv_payload).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(conv_obj) = conv_val.as_object() else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "not_found",
            "not_found",
            path,
            request_id,
        ));
    };
    let settings = conv_obj
        .get("settings")
        .or_else(|| conv_obj.get("metadata").and_then(|m| m.get("settings")));
    let mut protection: Option<(&'static str, &'static str)> = None;
    if conv_id.starts_with("coordinator-") {
        protection = Some(("coordinator_context_compaction_unsupported", "coordinator"));
    } else if let Some(project_path) = settings
        .and_then(Value::as_object)
        .and_then(|s| s.get("projectPath"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        protection = match super::projects::project_compaction_protection(
            routes,
            owner_id,
            project_path,
            conv_id,
        )
        .await
        {
            Ok(protection) => protection,
            Err(error) => {
                return Some(super::projects::project_error_response(
                    method, path, request_id, error,
                ));
            }
        };
    }

    // The owned metadata count is available even without the execution host.
    let metadata_count = conv_obj
        .get("metadata")
        .and_then(|metadata| metadata.get("msg_count"))
        .or_else(|| conv_obj.get("msgCount"))
        .or_else(|| conv_obj.get("msg_count"))
        .and_then(Value::as_i64);
    let tenant = crate::routes::tenant_id_str(principal);
    if let Some(response) = schedule_compaction_or_get_pending(
        routes,
        conv_id,
        owner_id,
        &tenant,
        protection.map(|(reason, _)| reason),
        method,
        path,
        request_id,
    )
    .await
    {
        return Some(response);
    }
    if metadata_count == Some(0) {
        return Some(v4_problem_with_code(
            method,
            StatusCode::UNPROCESSABLE_ENTITY,
            "nothing_to_compact",
            "nothing_to_compact",
            path,
            request_id,
        ));
    }

    let Some(execution) = routes.task_execution().cloned() else {
        return Some(v4_problem_with_code(
            method, StatusCode::CONFLICT, "compaction_requires_execution_host",
            "Compaction unavailable", path, request_id,
        ));
    };
    let document = match get_document(routes, conv_id, owner_id, 0, None).await {
        Ok(Some(document)) => Value::Object(document),
        Ok(None) => return Some(v4_problem_with_code(
            method, StatusCode::NOT_FOUND, "not_found", "not_found", path, request_id,
        )),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let conversation = conv_id.to_owned();
    let execution_tenant = tenant.clone();
    let billing = principal
        .filter(|principal| !principal.via_open_mode && !principal.account_user_id.is_empty())
        .filter(|_| super::billing::billing_enabled(&routes.data_dir()))
        .map(|principal| super::execution::CompactionBilling {
            wallet: principal.account_user_id.clone(),
            margin: super::billing::read_default_margin(&routes.data_dir()),
        });
    let result = tokio::task::spawn_blocking(move || {
        execution.compact_idle_conversation(owner_id, &execution_tenant, &conversation, &document, billing.as_ref())
    }).await;
    Some(match result {
        Ok(Ok(value)) => v4_json_response(method, StatusCode::OK, &value, request_id),
        Ok(Err(error))
            if error.status == StatusCode::CONFLICT && error.code == "compaction_conversation_busy" =>
        {
            return schedule_compaction_or_get_pending(
                routes, conv_id, owner_id, &tenant, Some("compaction_conversation_busy"), method, path, request_id,
            ).await;
        }
        Ok(Err(error)) => v4_problem(
            method, error.status, &error.code, &error.title, &error.detail, path, request_id,
        ),
        Err(_) => v4_problem_with_code(
            method, StatusCode::SERVICE_UNAVAILABLE, "compaction_execution_failed",
            "Compaction execution failed", path, request_id,
        ),
    })
}

async fn schedule_compaction_or_get_pending(
    routes: &NativeRoutes,
    conv_id: &str,
    owner_id: i64,
    tenant: &str,
    reason: Option<&str>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let response = |id: String, requested_at: i64, reason: Option<String>, already_scheduled| async move {
        let protection = match reason.as_deref() {
            Some("coordinator_context_compaction_unsupported") => Some("coordinator"),
            Some("project_context_compaction_unsupported") => Some("project"),
            _ => None,
        };
        let attached = if let Some(execution) = routes.task_execution().cloned().filter(|_| protection.is_none()) {
            let (conversation, tenant, request) = (conv_id.to_owned(), tenant.to_owned(), id.clone());
            tokio::task::spawn_blocking(move || {
                execution.hint_scheduled_compaction(owner_id, &tenant, &conversation, &request)
            }).await.unwrap_or(false)
        } else {
            false
        };
        v4_json_response(method, StatusCode::OK, &json!({
            "scheduled": true,
            "alreadyScheduled": already_scheduled,
            "requestId": id,
            "requestedAt": requested_at,
            "protection": protection,
            "appliesAt": if attached { "next_model_call" } else { "next_reply" },
        }), request_id)
    };
    let existing_marker = |row: &Value| -> Option<(String, i64, Option<String>)> {
        let marker = row.get("value")?;
        if row["version"].as_u64().is_none_or(|version| version == 0)
            || marker["owner"].as_i64() != Some(owner_id)
            || marker["conversationId"].as_str() != Some(conv_id)
        {
            return None;
        }
        let id = marker["requestId"].as_str()?;
        let requested_at = marker["requestedAt"].as_i64()?;
        Some((id.to_owned(), requested_at, marker["reason"].as_str().map(str::to_owned)))
    };
    let conflict = || v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "compaction_schedule_conflict",
        "The scheduled compaction changed; reload before retrying",
        path,
        request_id,
    );
    let respond_existing = |row: Value| async move {
        match existing_marker(&row) {
            Some((id, requested_at, reason)) => response(id, requested_at, reason, true).await,
            None => conflict(),
        }
    };

    let selector = scheduled_compaction_selector(conv_id, owner_id);
    match routes.query("record.get", selector.clone()).await {
        Ok(Value::Null) => {}
        Ok(row) => return Some(respond_existing(row).await),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
    let reason = reason?;
    let Ok(id) = random_hex(16) else {
        return Some(crate::routes::v4_internal_error(
            method, "Cannot assign a compaction request identity", path, request_id,
        ));
    };
    let requested_at = now_millis();
    let mut payload = selector.clone();
    payload.insert("value".to_owned(), json!({
        "owner": owner_id,
        "conversationId": conv_id,
        "requestId": id,
        "requestedAt": requested_at,
        "reason": reason,
    }));
    payload.insert("expected_version".to_owned(), Value::from(0));
    Some(match routes.command("record.put", payload, Some(format!("working-view-compaction:{id}"))).await {
        Ok(acknowledged) if acknowledged["version"].as_u64() == Some(1) => {
            response(id, requested_at, Some(reason.to_owned()), false).await
        }
        Ok(_) => crate::routes::v4_internal_error(
            method, "Storage did not acknowledge the compaction schedule", path, request_id,
        ),
        Err(error) if error.code == "database_conflict" => {
            match routes.query("record.get", selector).await {
                Ok(row) => respond_existing(row).await,
                Err(error) => v4_storage_problem(method, &error, path, request_id, false),
            }
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    })
}

fn compute_usage_recovery_budget(
    config: &Map<String, Value>,
    attempt: &Map<String, Value>,
) -> Map<String, Value> {
    let default_max_tokens: i64 = 100_000;
    let max_tokens_cap: i64 = 9_007_199_254_740_991;
    let reserve: i64 = match config.get("maxTokens") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64().filter(|&v| v > 0).unwrap_or(4096),
        _ => 4096,
    };
    let sized = 2i64.saturating_mul(reserve);
    let mut max_tokens = default_max_tokens.max(sized).min(max_tokens_cap);
    let mut max_tool_calls: i64 = 100;
    let mut duration_seconds: i64 = 900;
    if let Some(limits) = config.get("executionLimits").and_then(Value::as_object) {
        if let Some(cap) = limits.get("max_tokens").and_then(is_strict_int) {
            if cap >= 0 {
                max_tokens = max_tokens.min(cap);
            }
        }
        if let Some(cap) = limits.get("max_tool_calls").and_then(is_strict_int) {
            if cap >= 0 {
                max_tool_calls = max_tool_calls.min(cap);
            }
        }
        let deadline = limits.get("deadline").and_then(Value::as_f64);
        let created = attempt.get("createdAt").and_then(Value::as_f64);
        if let (Some(d), Some(c)) = (deadline, created) {
            if d.is_finite() && c.is_finite() {
                let dur = (d - c / 1000.0).ceil() as i64;
                duration_seconds = duration_seconds.min(dur).max(1);
            }
        }
    }
    let mut out = Map::new();
    out.insert("maxTokens".to_owned(), Value::from(max_tokens));
    out.insert("maxToolCalls".to_owned(), Value::from(max_tool_calls));
    out.insert("durationSeconds".to_owned(), Value::from(duration_seconds));
    out
}

fn usage_recovery_preliminary(
    conv_id: &str,
    turn_id: &str,
    source: &Map<String, Value>,
    attempt: &Map<String, Value>,
) -> (&'static str, Map<String, Value>) {
    let empty_map = Map::new();
    let projection = source
        .get("projection")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let config = attempt
        .get("config")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let budget = compute_usage_recovery_budget(config, attempt);
    let max_tokens = budget.get("maxTokens").and_then(Value::as_i64).unwrap_or(0);
    let actor_ok = source.get("actor").and_then(Value::as_str) == Some("assistant");
    let status_ok = matches!(
        source.get("status").and_then(Value::as_str),
        Some("failed" | "interrupted")
    );
    let usage_incomplete = projection.get("usageComplete") == Some(&Value::Bool(false));
    let att_status_ok = matches!(
        attempt.get("status").and_then(Value::as_str),
        Some("completed" | "failed" | "interrupted" | "superseded")
    );
    let reason = if !actor_ok || !status_ok || !usage_incomplete || !att_status_ok {
        "not_applicable"
    } else if (!json_val_truthy(config.get("model")) && !json_val_truthy(config.get("modelRef")))
        || max_tokens == 0
        || attempt.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || attempt.get("conversationId").and_then(Value::as_str) != Some(conv_id)
    {
        "configuration_unavailable"
    } else {
        "check_operations"
    };
    (reason, budget)
}

async fn load_usage_recovery_source_and_attempt(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    owner_id: i64,
) -> Result<(Map<String, Value>, Map<String, Value>), RouteStorageError> {
    let mut turn_payload = Map::new();
    turn_payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    turn_payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    turn_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let turn_val = routes.query("turn.get", turn_payload).await?;
    let Some(source) = turn_val.as_object().cloned() else {
        return Err(RouteStorageError::new(
            "database_not_found",
            "Turn not found",
            false,
            None,
            None,
        ));
    };
    let attempt = if let Some(att_id) = source
        .get("currentAttemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let mut att_payload = Map::new();
        att_payload.insert("attempt_id".to_owned(), Value::String(att_id.to_owned()));
        att_payload.insert("user_id".to_owned(), Value::from(owner_id));
        att_payload.insert("include_execution_config".to_owned(), Value::Bool(true));
        match routes.query("attempt.get", att_payload).await {
            Ok(Value::Object(m)) => m,
            Ok(_) => Map::new(),
            Err(err) => return Err(err),
        }
    } else {
        Map::new()
    };
    Ok((source, attempt))
}

fn build_usage_recovery_preview(
    conv_id: &str,
    turn_id: &str,
    source_proj_rev: i64,
    reason: &str,
    budget: &Map<String, Value>,
) -> Value {
    let mut b = budget.clone();
    let mt = b
        .get("maxTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(1);
    b.insert("maxTokens".to_owned(), Value::from(mt));
    json!({
        "ok": true,
        "conversationId": conv_id,
        "sourceTurnId": turn_id,
        "sourceProjectionRevision": source_proj_rev,
        "state": if reason == "ready" { "ready" } else { "blocked" },
        "reason": reason,
        "budget": Value::Object(b),
    })
}

async fn handle_usage_recovery_get_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        let mut resp = native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
        return Some(resp);
    };
    let (source, attempt) =
        match load_usage_recovery_source_and_attempt(routes, conv_id, turn_id, owner_id).await {
            Ok(pair) => pair,
            Err(err) => {
                let mut resp = native_turn_command_error(
                    method,
                    &err,
                    "turn.usage_recovery.inspect",
                    request_id,
                );
                resp.headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
                return Some(resp);
            }
        };
    let (reason, budget) = usage_recovery_preliminary(conv_id, turn_id, &source, &attempt);
    if reason == "check_operations" {
        return None;
    }
    let proj_rev = source
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let preview = build_usage_recovery_preview(conv_id, turn_id, proj_rev, reason, &budget);
    let mut resp = raw_v3_ok(method, &preview);
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    Some(resp)
}

fn raw_v3_lifecycle_conflict(
    method: &Method,
    code: &str,
    message: &str,
    source: &Map<String, Value>,
) -> Response<BoxBody> {
    let mut conflict_turn = Map::new();
    for field in [
        "conversationId",
        "turnId",
        "currentAttemptId",
        "projectionRevision",
    ] {
        if let Some(v) = source.get(field) {
            conflict_turn.insert(field.to_owned(), v.clone());
        }
    }
    let mut payload = Map::new();
    payload.insert("ok".to_owned(), Value::Bool(false));
    payload.insert(
        "error".to_owned(),
        json!({ "kind": code, "message": message }),
    );
    if !conflict_turn.is_empty() {
        payload.insert("conflictTurn".to_owned(), Value::Object(conflict_turn));
    }
    let bytes =
        serde_json::to_vec(&Value::Object(payload)).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[])
}

#[allow(clippy::too_many_arguments)]
async fn handle_usage_recovery_post_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        ));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        false,
        Some(&[
            "commandId",
            "expectedProjectionRevision",
            "confirmed",
            "budget",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            ));
        }
    };
    let cmd_ok = parsed
        .get("commandId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 256);
    let expected_rev = parsed
        .get("expectedProjectionRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 0);
    let confirmed_ok = parsed.get("confirmed") == Some(&Value::Bool(true));
    let budget_ok = parsed
        .get("budget")
        .and_then(Value::as_object)
        .is_some_and(|b| {
            b.len() == 3
                && b.get("maxTokens")
                    .and_then(is_strict_int)
                    .is_some_and(|v| (1..=9_007_199_254_740_991).contains(&v))
                && b.get("maxToolCalls")
                    .and_then(is_strict_int)
                    .is_some_and(|v| (0..=9_007_199_254_740_991).contains(&v))
                && b.get("durationSeconds")
                    .and_then(is_strict_int)
                    .is_some_and(|v| (1..=86_400).contains(&v))
        });
    if !cmd_ok || expected_rev.is_none() || !confirmed_ok || !budget_ok {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "RecoverUsageRequest contract violation",
            None,
            request_id,
        ));
    }
    let expected_rev = expected_rev.unwrap();

    let (source, attempt) =
        match load_usage_recovery_source_and_attempt(routes, conv_id, turn_id, owner_id).await {
            Ok(pair) => pair,
            Err(err) => {
                return Some(native_turn_command_error(
                    method,
                    &err,
                    "turn.usage_recovery",
                    request_id,
                ));
            }
        };
    let (reason, _budget) = usage_recovery_preliminary(conv_id, turn_id, &source, &attempt);
    let source_rev = source
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if expected_rev != source_rev {
        return Some(raw_v3_lifecycle_conflict(
            method,
            "projection_conflict",
            "Saved progress changed. Check recovery again.",
            &source,
        ));
    }
    if reason != "check_operations" {
        return Some(raw_v3_lifecycle_conflict(
            method,
            "usage_recovery_blocked",
            reason,
            &source,
        ));
    }
    // Ready / check_operations creates a new turn and starts execution -> fall through.
    None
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
