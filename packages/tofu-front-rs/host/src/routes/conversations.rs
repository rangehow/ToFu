//! Native Rust handlers for API v4 conversation, compaction, queue & turn routes:
//! - `GET` / `HEAD` `/api/v4/conversations` (mirrors `routes/conversations.py:list_convs`)
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}` (mirrors `routes/conversations.py:get_conv`)
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/preview`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/messages/by-id/{msgId}/activity`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/compactions`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/compactions/{archiveId}`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/rounds`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/history`
//! - `GET` / `HEAD` `/api/v4/conversations/{conversationId}/turns/{turnId}`
//! - `GET` / `HEAD` `/api/v4/chat/queue/{conversationId}`
//! - `GET` / `HEAD` `/api/v4/chat/autopilot/report`
//! - `PATCH` `/api/v4/chat/tool-state/{conversationId}`
//! - `POST` `/api/v4/conversations/branches/classify`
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
use crate::routes::{
    http_idempotency_command_id, if_none_match_matches, json_bytes_response, native_error_response,
    native_storage_error_response, now_millis, parse_json_body, percent_decode_segment, random_hex,
    require_owner_id, sort_json_value, v4_bad_request, v4_conditional_read_response, v4_conflict,
    v4_envelope_json, v4_json_response, v4_not_found, v4_problem, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, ETAG};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

const CONVERSATION_SETTINGS_JSON: &str =
    include_str!("../../../../../contracts/conversation_settings_v1.json");

const MAX_LIST_LIMIT: i64 = 1_000;
const MAX_WINDOW: i64 = 500;
const SIDEBAR_DEFAULT_LIMIT: i64 = 500;
const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_TURN_HISTORY_PAGE: i64 = 256;
const WINDOW_BYTES_MIN: i64 = 65_536;
const WINDOW_BYTES_MAX: i64 = 16_777_216;
const STREAMING_HEAD_READ_ATTEMPTS: usize = 4;
const CONVERSATION_TASK_KIND: &str = "conversation-attempt";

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
            [raw_id, "restore"] | [raw_id, "clone"] => {
                method == Method::POST && percent_decode_segment(raw_id).is_some()
            }
            ["branches", "classify"] => method == Method::POST,
            [raw_id, "turns", "delete"] => {
                method == Method::POST && percent_decode_segment(raw_id).is_some()
            }
            [raw_id, "turns", raw_turn, "lanes"] => {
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
        ["branches", "classify"] => {
            if method != Method::POST {
                return None;
            }
            Some(handle_classify_branch(
                method, path, headers, body, principal, request_id,
            ))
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
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let conv_id = percent_decode_segment(raw_conv_id)?;
            let turn_id = percent_decode_segment(raw_turn_id)?;
            handle_turn_read(routes, &conv_id, &turn_id, method, principal, request_id).await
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

fn public_settings(settings: Option<&Value>, sidebar: bool) -> Value {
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

async fn get_document(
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

    // Strong ETag matching `routes/conversations.py:_etag(page_items)` byte-for-byte
    // (`sort_keys=True, separators=(",", ":")`).
    let sorted_items = sort_json_value(&Value::Array(page_items));
    let items_json = serde_json::to_string(&sorted_items).unwrap_or_else(|_| "[]".to_owned());
    let mut hasher = Sha256::new();
    hasher.update(items_json.as_bytes());
    let etag = hex::encode(hasher.finalize());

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

    if if_none_match_matches(headers, &etag, false) {
        let mut response = Response::new(full_body(Bytes::new()));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        return response;
    }

    let sorted_data = sort_json_value(&Value::Object(data_obj));
    let data_json = serde_json::to_string(&sorted_data).unwrap_or_else(|_| "{}".to_owned());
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

    // Reference-segment rewriting (`segmentPayload=refs`) stays with Python.
    if segment_payload == "refs" || tool_payload != "full" || provider_replay != "full" {
        return None;
    }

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
        if !normalize_public_turn(turn) {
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

    let q = |value: &str| serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
    let next_before_json =
        serde_json::to_string(&next_before_ordinal).unwrap_or_else(|_| "null".to_owned());
    let turns_json = serde_json::to_string(&turns).unwrap_or_else(|_| "[]".to_owned());
    let attempts_json = serde_json::to_string(&attempts).unwrap_or_else(|_| "[]".to_owned());
    let body = format!(
        "{{\"ok\":true,\"contract\":\"tofu.conversation-sync.turn-page/v1\",\"conversationId\":{},\"conversationRevision\":{},\"syncSeq\":{},\"cursor\":{},\"laneId\":{},\"beforeOrdinal\":{},\"nextBeforeOrdinal\":{},\"hasMore\":{},\"totalTurns\":{},\"turns\":{},\"attempts\":{}}}",
        q(conv_id),
        conversation_revision,
        page_seq,
        q(&cursor),
        q(out_lane_id),
        out_before_ordinal,
        next_before_json,
        has_more,
        total_turns,
        turns_json,
        attempts_json,
    )
    .into_bytes();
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
    if download {
        // Explicit attachment download preserves raw insertion-ordered JSON
        // bytes + Content-Disposition in Python.
        return None;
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
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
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
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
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

    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert(
        "destination_conv_id".to_owned(),
        Value::String(dest_id.clone()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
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

fn raw_v3_ok(method: &Method, val: &Value) -> Response<BoxBody> {
    let mut owned = val.clone();
    if let Some(obj) = owned.as_object_mut() {
        obj.entry("ok".to_owned()).or_insert(Value::Bool(true));
    }
    let bytes = serde_json::to_vec(&owned).unwrap_or_else(|_| b"{\"ok\":true}".to_vec());
    json_bytes_response(method, StatusCode::OK, bytes, None, &[])
}

fn native_turn_command_error(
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
    if conversation_has_active_worker_job(routes, owner_id, conv_id).await {
        // Active task may already be applying this scheduled compaction; fall through to Python.
        return None;
    }
    let key = format!("{owner_id}:{}", sha256_hex_bytes(conv_id.as_bytes()));
    let mut get_payload = Map::new();
    get_payload.insert(
        "namespace".to_owned(),
        Value::String(SCHEDULED_COMPACTION_NAMESPACE.to_owned()),
    );
    get_payload.insert("key".to_owned(), Value::String(key.clone()));

    let row = match routes.query("record.get", get_payload).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let mut cancelled = false;
    if let Some(obj) = row.as_object() {
        let ver = obj.get("version").and_then(Value::as_i64).unwrap_or(0);
        if let Some(val) = obj.get("value").and_then(Value::as_object) {
            if val.get("owner").and_then(Value::as_i64) == Some(owner_id)
                && val.get("conversationId").and_then(Value::as_str) == Some(conv_id)
                && val.get("requestId").and_then(Value::as_str) == Some(compaction_req_id)
                && ver >= 1
            {
                let mut del_payload = Map::new();
                del_payload.insert(
                    "namespace".to_owned(),
                    Value::String(SCHEDULED_COMPACTION_NAMESPACE.to_owned()),
                );
                del_payload.insert("key".to_owned(), Value::String(key));
                del_payload.insert("expected_version".to_owned(), Value::from(ver));
                let cmd_id = format!("working-view-compaction-clear:{compaction_req_id}");
                match routes
                    .command("record.delete", del_payload, Some(cmd_id))
                    .await
                {
                    Ok(res) => {
                        cancelled = res.get("deleted").and_then(Value::as_bool).unwrap_or(false);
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
            "applying": false,
        }),
        request_id,
    ))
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
}
