//! Native Rust handlers for API v4 channel reads and thread configuration
//! mutations (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-channels-router/src/channels/*`):
//! - `GET` / `HEAD` `/api/v4/channels/github`
//! - `GET` / `HEAD` `/api/v4/channels/{wecom,qq,wechat}` (a waiting WeChat
//!   login renders its QR payload as a native PNG data URI)
//! - `GET` / `HEAD` `/api/v4/channels/{dx,github,wecom,qq,wechat}/threads`
//! - `PUT` `/api/v4/channels/{dx,github,wecom,qq,wechat}/threads/{thread_key}`
//!   (multi-segment `<path:thread_key>` for GitHub `owner/repo#number`)
//! - `GET` / `HEAD` `/api/v4/channels/outbox`
//! - `GET` / `HEAD` `/api/v4/channels/outbox/{id}/attachments/{idx}` for published
//!   originals and workspace originals with verified registration.
//! - `POST` `/api/v4/channels/outbox/{item_id}/{approve,discard}`
//! - `GET` / `HEAD` `/api/v4/channels/audit`
//!
//! Unavailable out-of-tree adapter:
//! - `GET`/`PUT /api/v4/channels/dx` and `POST /api/v4/channels/dx/command-chat`
//!   return `409 channel_unavailable` natively.
//! - Enabling or live-probing 企业微信/QQ requires the resident platform
//!   runtime. 微信 QR login start, redirect/status polling and token storage
//!   are native here.
//!
//! GitHub Settings updates use the authenticated resident execution port.

use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::router::global_router_conversation_id;
use crate::routes::{
    now_millis, parse_json_body, percent_decode_path, percent_decode_segment, query_param,
    random_hex, require_owner_id, sha256_hex, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_internal_error, v4_json_response, v4_problem_with_code,
    v4_problem_with_headers, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
    RouteStore,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE,
    RETRY_AFTER,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tofu_channels_router::channels::{
    attachments, model as channel_model, outbox, platforms, registry,
};

pub mod bridge_common;
pub mod egress;
pub mod feishu_bridge;
pub mod inbound_delivery;
mod outbox_approval;
pub mod owner_progress;
pub mod protocol_bridge;
pub mod qq_bridge;
#[cfg(unix)]
mod registered_workspace;
pub mod supervisor;
#[cfg(test)]
#[path = "channels/tests.rs"]
mod supervisor_tests;
pub mod telegram_bridge;
pub mod webhook_bridge;
pub mod wechat;
pub mod wechat_bridge;
pub mod wecom_bridge;

const CHANNELS_NAMESPACE: &str = "channels.v1";
const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
const THREAD_PAGE_LIMIT: usize = 200;
const AUDIT_PAGE_LIMIT: usize = 32;
const RECORD_LIST_MAX: usize = 1000;
const OWNER_NOTE_MAX_CHARS: usize = 2000;
const APPROVAL_CODE_LEN: usize = 6;
const DEFAULT_REPLY_POLICY: &str = "notify";

const CONFIGURABLE_MODES: [&str; 3] = ["watch", "mentions", "ignore"];
const REPLY_POLICIES: [&str; 4] = ["auto", "draft", "notify", "never"];

#[derive(Debug)]
enum ChannelRoute {
    Registry,
    DxAccount,
    DxCommandChat,
    GitHubAccount,
    BotAccount(String),
    FeishuInbound,
    WebhookInbound,
    Threads(String),
    UpdateThread(String, String),
    Outbox,
    OutboxApprove(String),
    OutboxDiscard(String),
    OutboxRetry(String),
    OutboxAttachment(String, usize),
    Audit,
}

fn match_channel_name(raw: &str) -> Option<String> {
    registry::lookup(raw).map(|spec| spec.channel)
}

fn match_bot_channel(raw: &str) -> Option<String> {
    registry::lookup(raw)
        .filter(|spec| spec.bot_channel && !spec.retired)
        .map(|spec| spec.channel)
}

fn known_channels_error_text() -> String {
    let names: Vec<String> = registry::all_channels()
        .into_iter()
        .map(|spec| format!("'{}'", spec.channel))
        .collect();
    format!("channel must be one of [{}]", names.join(", "))
}

fn match_route(path: &str) -> Option<ChannelRoute> {
    if path == "/api/v4/channels/registry" {
        return Some(ChannelRoute::Registry);
    }
    if path == "/api/v4/channels/outbox" {
        return Some(ChannelRoute::Outbox);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/channels/outbox/") {
        if let Some(raw_item_id) = rest.strip_suffix("/approve") {
            if !raw_item_id.is_empty() && !raw_item_id.contains('/') {
                return Some(ChannelRoute::OutboxApprove(percent_decode_segment(
                    raw_item_id,
                )?));
            }
        }
        if let Some(raw_item_id) = rest.strip_suffix("/discard") {
            if !raw_item_id.is_empty() && !raw_item_id.contains('/') {
                return Some(ChannelRoute::OutboxDiscard(percent_decode_segment(
                    raw_item_id,
                )?));
            }
        }
        if let Some(raw_item_id) = rest.strip_suffix("/retry") {
            if !raw_item_id.is_empty() && !raw_item_id.contains('/') {
                return Some(ChannelRoute::OutboxRetry(percent_decode_segment(
                    raw_item_id,
                )?));
            }
        }
        if let Some((raw_item_id, raw_idx)) = rest.split_once("/attachments/") {
            if !raw_item_id.is_empty()
                && !raw_item_id.contains('/')
                && !raw_idx.is_empty()
                && raw_idx.bytes().all(|b| b.is_ascii_digit())
            {
                let idx = raw_idx.parse::<usize>().ok()?;
                return Some(ChannelRoute::OutboxAttachment(
                    percent_decode_segment(raw_item_id)?,
                    idx,
                ));
            }
        }
        return None;
    }
    if path == "/api/v4/channels/audit" {
        return Some(ChannelRoute::Audit);
    }
    let rest = path.strip_prefix("/api/v4/channels/")?;
    if rest.is_empty() {
        return None;
    }
    if rest == "dx" {
        return Some(ChannelRoute::DxAccount);
    }
    if rest == "dx/command-chat" {
        return Some(ChannelRoute::DxCommandChat);
    }
    if rest == "feishu/inbound" {
        return Some(ChannelRoute::FeishuInbound);
    }
    if rest == "webhook/inbound" {
        return Some(ChannelRoute::WebhookInbound);
    }
    if rest == "github" {
        return Some(ChannelRoute::GitHubAccount);
    }
    if let Some(bot) = match_bot_channel(rest) {
        return Some(ChannelRoute::BotAccount(bot));
    }
    let (head, tail) = rest.split_once('/')?;
    let channel = match_channel_name(head)?;
    if tail == "threads" {
        return Some(ChannelRoute::Threads(channel));
    }
    let raw_key = tail.strip_prefix("threads/")?;
    if raw_key.is_empty() {
        return None;
    }
    let decoded = if channel == "github" {
        percent_decode_path(raw_key)?
    } else {
        if raw_key.contains('/') {
            return None;
        }
        percent_decode_segment(raw_key)?
    };
    Some(ChannelRoute::UpdateThread(channel, decoded))
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(
            ChannelRoute::DxAccount | ChannelRoute::GitHubAccount | ChannelRoute::BotAccount(_),
        ) => *method == Method::PUT,
        Some(
            ChannelRoute::DxCommandChat
            | ChannelRoute::FeishuInbound
            | ChannelRoute::WebhookInbound
            | ChannelRoute::OutboxApprove(_)
            | ChannelRoute::OutboxDiscard(_)
            | ChannelRoute::OutboxRetry(_),
        ) => *method == Method::POST,
        Some(ChannelRoute::UpdateThread(_, _)) => *method == Method::PUT,
        _ => false,
    }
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
    match match_route(path)? {
        ChannelRoute::Registry => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if !ctx.has_scope("conversations") {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope: conversations",
                    path,
                    request_id,
                ));
            }
            let include_retired = query_param(query, "include_retired").as_deref() == Some("true");
            let data = registry::registry_view_json(include_retired);
            Some(v4_conditional_read_response(
                method, headers, &data, request_id,
            ))
        }
        ChannelRoute::DxAccount => match *method {
            Method::GET | Method::HEAD => {
                let Some(ctx) = principal else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                if require_owner_id(principal).is_none() {
                    return Some(v4_unauthorized(method, path, request_id));
                }
                if !ctx.has_scope("conversations") {
                    return Some(v4_forbidden(
                        method,
                        "Missing required scope: conversations",
                        path,
                        request_id,
                    ));
                }
                Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "channel_unavailable",
                    "The dx channel is not installed on this server",
                    path,
                    request_id,
                ))
            }
            Method::PUT => {
                let Some(ctx) = principal else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                if require_owner_id(principal).is_none() {
                    return Some(v4_unauthorized(method, path, request_id));
                }
                if !ctx.has_scope("admin") {
                    return Some(v4_forbidden(
                        method,
                        "Missing required scope: admin",
                        path,
                        request_id,
                    ));
                }
                if let Err(detail) = parse_json_body(
                    body,
                    headers,
                    true,
                    false,
                    Some(&["assistantNote", "commandChat", "enabled", "mis", "robot"]),
                ) {
                    return Some(v4_bad_request(method, &detail, path, request_id));
                }
                Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "channel_unavailable",
                    "The dx channel is not installed on this server",
                    path,
                    request_id,
                ))
            }
            _ => None,
        },
        ChannelRoute::DxCommandChat => {
            if *method != Method::POST {
                return None;
            }
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if !ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope: admin",
                    path,
                    request_id,
                ));
            }
            if let Err(detail) = parse_json_body(body, headers, true, false, Some(&[])) {
                return Some(v4_bad_request(method, &detail, path, request_id));
            }
            Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "channel_unavailable",
                "The dx channel is not installed on this server",
                path,
                request_id,
            ))
        }
        ChannelRoute::GitHubAccount => match *method {
            Method::GET | Method::HEAD => Some(
                handle_github_account(routes, method, path, headers, principal, request_id).await,
            ),
            Method::PUT => {
                handle_github_account_update(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        ChannelRoute::BotAccount(channel) => match *method {
            Method::GET | Method::HEAD => {
                handle_bot_account(
                    routes, &channel, method, path, headers, principal, request_id,
                )
                .await
            }
            Method::PUT => {
                handle_bot_account_update(
                    routes, &channel, method, path, headers, body, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        ChannelRoute::FeishuInbound => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_feishu_inbound(
                    routes, method, path, query, headers, body, principal, request_id,
                )
                .await,
            )
        }
        ChannelRoute::WebhookInbound => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_webhook_inbound(
                    routes, method, path, query, headers, body, principal, request_id,
                )
                .await,
            )
        }
        ChannelRoute::Threads(channel) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_thread_page(
                    routes, &channel, method, path, query, headers, principal, request_id,
                )
                .await,
            )
        }
        ChannelRoute::UpdateThread(channel, thread_key) => {
            if method != Method::PUT {
                return None;
            }
            Some(
                handle_update_thread(
                    routes,
                    &channel,
                    &thread_key,
                    method,
                    path,
                    headers,
                    body,
                    principal,
                    request_id,
                )
                .await,
            )
        }
        ChannelRoute::Outbox => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_outbox(routes, method, path, query, headers, principal, request_id).await)
        }
        ChannelRoute::OutboxApprove(item_id) => {
            if *method != Method::POST {
                return None;
            }
            if routes.task_execution().is_some() {
                return Some(
                    outbox_approval::approve(routes, &item_id, method, path, principal, request_id)
                        .await,
                );
            }
            handle_approve_outbox(routes, &item_id, method, path, principal, request_id).await
        }
        ChannelRoute::OutboxDiscard(item_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(handle_discard_outbox(routes, &item_id, method, path, principal, request_id).await)
        }
        ChannelRoute::OutboxRetry(item_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(handle_retry_outbox(routes, &item_id, method, path, principal, request_id).await)
        }
        ChannelRoute::OutboxAttachment(item_id, index) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_outbox_attachment(routes, &item_id, index, method, path, principal, request_id)
                .await
        }
        ChannelRoute::Audit => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_audit(routes, method, path, query, headers, principal, request_id).await)
        }
    }
}

// ── Channel error responses (mirrors packages/tofu-front-rs/host/src/routes) ───────

fn channel_error(
    method: &Method,
    code: &str,
    detail: &str,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    if code == "not_found" {
        return v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            code,
            "not_found",
            path,
            request_id,
        );
    }
    if matches!(
        code,
        "invalid_update"
            | "invalid_thread"
            | "invalid_mode"
            | "invalid_note"
            | "invalid_reply_policy"
            | "invalid_decision"
            | "invalid_event_id"
            | "invalid_cursor"
            | "invalid_channel"
            | "auth_failed"
            | "token_unsupported"
            | "credential_missing"
    ) {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            code,
            detail,
            path,
            request_id,
        );
    }
    if matches!(
        code,
        "skill_missing"
            | "bridge_failed"
            | "engine_error"
            | "identity_unavailable"
            | "group_create_failed"
            | "github_unavailable"
            | "rate_limited"
            | "qq_unavailable"
            | "wechat_unavailable"
            | "feishu_unavailable"
            | "telegram_unavailable"
    ) {
        return v4_problem_with_headers(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            code,
            "Service unavailable",
            detail,
            path,
            request_id,
            &[(RETRY_AFTER, HeaderValue::from_static("2"))],
        );
    }
    v4_problem_with_code(method, StatusCode::CONFLICT, code, detail, path, request_id)
}

// ── ThreadKey parsing & channel policy ────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
struct ThreadKey {
    channel: String,
    kind: String,
    canonical: String,
}

const INVALID_THREAD_KEY_DETAIL: &str =
    "Thread key must look like wecom:uid:<id>, feishu:uid:<id>, or github:<owner>/<repo>#<number>";

fn parse_thread_key(raw: &str) -> Result<ThreadKey, &'static str> {
    let parsed = channel_model::ThreadKey::parse(raw).map_err(|_| INVALID_THREAD_KEY_DETAIL)?;
    let canonical = parsed.as_str_repr();
    Ok(ThreadKey {
        channel: parsed.channel,
        kind: parsed.kind,
        canonical,
    })
}

fn default_mode_for_kind(kind: &str) -> &'static str {
    match kind {
        "uid" | "issue" => "mentions",
        _ => "ignore",
    }
}

fn is_command_chat(thread: &ThreadKey, account: Option<&Map<String, Value>>) -> bool {
    account
        .and_then(|a| a.get("commandChat"))
        .and_then(Value::as_str)
        == Some(thread.canonical.as_str())
}

fn github_repo_rule<'a>(
    thread: &ThreadKey,
    account: Option<&'a Map<String, Value>>,
) -> Option<&'a Value> {
    if thread.channel != "github" {
        return None;
    }
    let repo = thread.canonical.strip_prefix("github:")?.split_once('#')?.0;
    account?.get("repoRules")?.as_array()?.iter().find(|rule| {
        rule.get("repo")
            .and_then(Value::as_str)
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(repo))
    })
}

fn effective_mode(
    thread: &ThreadKey,
    record: Option<&Map<String, Value>>,
    account: Option<&Map<String, Value>>,
) -> String {
    if is_command_chat(thread, account) {
        return "command".to_owned();
    }
    if let Some(override_mode) = record
        .and_then(|r| r.get("mode"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return override_mode.to_owned();
    }
    if let Some(repo_mode) = github_repo_rule(thread, account)
        .and_then(|rule| rule.get("mode"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return repo_mode.to_owned();
    }
    default_mode_for_kind(&thread.kind).to_owned()
}

fn effective_reply_policy(
    thread: &ThreadKey,
    record: Option<&Map<String, Value>>,
    account: Option<&Map<String, Value>>,
) -> String {
    if let Some(policy) = record
        .and_then(|r| r.get("replyPolicy"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return policy.to_owned();
    }
    if let Some(repo_policy) = github_repo_rule(thread, account)
        .and_then(|rule| rule.get("replyPolicy"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return repo_policy.to_owned();
    }
    DEFAULT_REPLY_POLICY.to_owned()
}

fn github_repo_rules_view(account: &Map<String, Value>) -> Vec<Value> {
    account
        .get("repoRules")
        .and_then(|raw| tofu_channels_router::channels::github::normalize_repo_rules(raw).ok())
        .unwrap_or_default()
}

fn thread_view(
    record: &Map<String, Value>,
    account: Option<&Map<String, Value>>,
) -> Result<Value, String> {
    let raw_key = record.get("key").and_then(Value::as_str).unwrap_or("");
    let thread = parse_thread_key(raw_key)?;
    let mode_override = record
        .get("mode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    let reply_override = record
        .get("replyPolicy")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    let subscribers = record
        .get("subscribers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let title = record
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let note = record
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(json!({
        "key": thread.canonical,
        "kind": thread.kind,
        "title": title,
        "mode": effective_mode(&thread, Some(record), account),
        "modeOverride": mode_override,
        "replyPolicy": effective_reply_policy(&thread, Some(record), account),
        "replyPolicyOverride": reply_override,
        "isCommandChat": is_command_chat(&thread, account),
        "subscribers": subscribers,
        "lastEventAtMs": record.get("lastEventAtMs").cloned().unwrap_or(Value::Null),
        "watermark": record.get("watermark").cloned().unwrap_or(Value::Null),
        "note": note,
    }))
}

// ── Storage helpers for channels.v1 ───────────────────────────────────

async fn store_get(
    routes: &NativeRoutes,
    key: &str,
) -> Result<(Option<Map<String, Value>>, i64), RouteStorageError> {
    store_get_with(&routes.store, key).await
}

async fn store_get_with(
    store: &RouteStore,
    key: &str,
) -> Result<(Option<Map<String, Value>>, i64), RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(CHANNELS_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key.to_owned()));
    if let Some(uid) = key
        .strip_prefix('u')
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(raw_uid, _)| raw_uid.parse::<i64>().ok())
        .filter(|&id| id > 0)
    {
        payload.insert("user_id".to_owned(), Value::from(uid));
    }
    let row = store.query("record.get", payload).await?;
    let Some(obj) = row.as_object() else {
        return Ok((None, 0));
    };
    let val = obj.get("value").and_then(Value::as_object).cloned();
    let ver = obj.get("version").and_then(Value::as_i64).unwrap_or(0);
    Ok((val, ver))
}

async fn store_put(
    routes: &NativeRoutes,
    key: &str,
    value: Map<String, Value>,
    expected_version: i64,
) -> Result<i64, RouteStorageError> {
    store_put_with(&routes.store, key, value, expected_version).await
}

async fn store_put_with(
    store: &RouteStore,
    key: &str,
    value: Map<String, Value>,
    expected_version: i64,
) -> Result<i64, RouteStorageError> {
    let suffix = random_hex(16).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(CHANNELS_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key.to_owned()));
    payload.insert("value".to_owned(), Value::Object(value));
    payload.insert("expected_version".to_owned(), Value::from(expected_version));
    let receipt = store
        .command("record.put", payload, Some(format!("channels:{suffix}")))
        .await?;
    receipt["version"]
        .as_i64()
        .filter(|version| Some(*version) == expected_version.checked_add(1))
        .ok_or_else(|| {
            RouteStorageError::new(
                "database_integrity",
                "Channel update returned an invalid version receipt",
                false,
                None,
                None,
            )
        })
}

async fn store_list(
    routes: &NativeRoutes,
    prefix: &str,
    after: &str,
    before: &str,
    limit: usize,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    store_list_with(&routes.store, prefix, after, before, limit).await
}

async fn store_list_with_options(
    store: &RouteStore,
    prefix: &str,
    after: &str,
    before: &str,
    limit: usize,
    include_value: bool,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(CHANNELS_NAMESPACE.to_owned()),
    );
    payload.insert("prefix".to_owned(), Value::String(prefix.to_owned()));
    payload.insert("limit".to_owned(), Value::from(limit as i64));
    payload.insert("include_value".to_owned(), Value::Bool(include_value));
    if !after.is_empty() {
        payload.insert("after_key".to_owned(), Value::String(after.to_owned()));
    }
    if !before.is_empty() {
        payload.insert("before_key".to_owned(), Value::String(before.to_owned()));
    }
    let result = store.query("record.list", payload).await?;
    let Some(rows) = result.as_array() else {
        return Ok(Vec::new());
    };
    Ok(rows.iter().filter_map(|r| r.as_object().cloned()).collect())
}

async fn store_list_with(
    store: &RouteStore,
    prefix: &str,
    after: &str,
    before: &str,
    limit: usize,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    store_list_with_options(store, prefix, after, before, limit, true).await
}

async fn store_scan_keys_with(
    store: &RouteStore,
    prefix: &str,
) -> Result<Vec<String>, RouteStorageError> {
    let mut keys = Vec::new();
    let mut after = String::new();
    loop {
        let rows =
            store_list_with_options(store, prefix, &after, "", RECORD_LIST_MAX, false).await?;
        let count = rows.len();
        let last_key = rows
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for row in rows {
            if let Some(key) = row.get("key").and_then(Value::as_str) {
                keys.push(key.to_owned());
            }
        }
        if count < RECORD_LIST_MAX || last_key.is_empty() || last_key == after {
            break;
        }
        after = last_key;
    }
    Ok(keys)
}

async fn store_scan(
    routes: &NativeRoutes,
    prefix: &str,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    store_scan_with(&routes.store, prefix).await
}

async fn store_scan_with(
    store: &RouteStore,
    prefix: &str,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    let mut all = Vec::new();
    let mut after = String::new();
    loop {
        let rows = store_list_with(store, prefix, &after, "", RECORD_LIST_MAX).await?;
        let count = rows.len();
        let last_key = rows
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        all.extend(rows);
        if count < RECORD_LIST_MAX || last_key.is_empty() || last_key == after {
            break;
        }
        after = last_key;
    }
    Ok(all)
}

async fn read_vault_hint(routes: &NativeRoutes, name: &str) -> String {
    let vault_path = routes.config_dir().join("credentials_vault.json");
    let Ok(Ok(text)) = crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&vault_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    else {
        return String::new();
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
        return String::new();
    };
    let Some(entries) = root.get("entries").and_then(Value::as_object) else {
        return String::new();
    };
    let Some(entry) = entries.get(name).and_then(Value::as_object) else {
        return String::new();
    };
    entry
        .get("hint")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("****")
        .to_owned()
}

fn github_web_base_url(api_base: &str) -> String {
    if api_base == DEFAULT_GITHUB_API_BASE {
        return "https://github.com".to_owned();
    }
    if let Some(stripped) = api_base.strip_suffix("/api/v3") {
        return stripped.to_owned();
    }
    if let Ok(parsed) = url::Url::parse(api_base) {
        let host = parsed.host_str().unwrap_or("");
        return match parsed.port() {
            Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
            None => format!("{}://{host}", parsed.scheme()),
        };
    }
    api_base.to_owned()
}

// ── Account reads ─────────────────────────────────────────────────────

async fn handle_github_account(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let key = format!("u{owner_id}/account/github");
    let account = match store_get(routes, &key).await {
        Ok((val, _)) => val.unwrap_or_default(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let empty_map = Map::new();
    let status = account
        .get("status")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let poll = account
        .get("poll")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let credential = match account.get("credential").and_then(Value::as_object) {
        Some(c) => {
            let name = c
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let hint = read_vault_hint(routes, &name).await;
            let managed = c.get("managed").and_then(Value::as_bool).unwrap_or(false);
            Some(json!({"name": name, "hint": hint, "managed": managed}))
        }
        None => None,
    };
    let api_base = account
        .get("apiBaseUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GITHUB_API_BASE)
        .to_owned();
    let web_base = github_web_base_url(&api_base);
    let router_id = global_router_conversation_id(routes, owner_id).await;
    let identity = match account.get("identity") {
        Some(v) if !v.is_null() => v.clone(),
        _ => Value::Null,
    };
    let data = json!({
        "channel": "github",
        "enabled": account.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "identity": identity,
        "status": {
            "state": status.get("state").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("disabled"),
            "detail": status.get("detail").and_then(Value::as_str).unwrap_or(""),
            "updatedAtMs": status.get("updatedAtMs").and_then(Value::as_i64).unwrap_or(0),
            "connectedAtMs": status.get("connectedAtMs").cloned().unwrap_or(Value::Null),
        },
        "credential": credential.unwrap_or(Value::Null),
        "apiBaseUrl": api_base,
        "webBaseUrl": web_base,
        "poll": {
            "intervalS": poll.get("intervalS").cloned().unwrap_or(Value::Null),
            "lastPollAtMs": poll.get("lastAtMs").cloned().unwrap_or(Value::Null),
            "nextPollAtMs": poll.get("nextAtMs").cloned().unwrap_or(Value::Null),
        },
        "repoRules": github_repo_rules_view(&account),
        "routerConversationId": router_id,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

fn channel_runtime_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "channel_runtime_unavailable",
        "This channel operation needs the resident channel runtime",
        path,
        request_id,
    )
}

async fn handle_bot_account(
    routes: &NativeRoutes,
    channel: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let key = format!("u{owner_id}/account/{channel}");
    let account = match store_get(routes, &key).await {
        Ok((val, _)) => val.unwrap_or_default(),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let login_view = match account.get("login").and_then(Value::as_object) {
        None => Value::Null,
        Some(login) if login.is_empty() => Value::Null,
        Some(login) => {
            let state = login
                .get("state")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("failed");
            let qr_data_uri = if state == "waiting" {
                login
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .and_then(crate::routes::mobile::qr_png_data_uri)
                    .map(Value::String)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            json!({
                "state": state,
                "qrDataUri": qr_data_uri,
                "detail": login.get("detail").and_then(Value::as_str).unwrap_or(""),
            })
        }
    };

    let empty_map = Map::new();
    let status = account
        .get("status")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let credential = match account.get("credential").and_then(Value::as_object) {
        Some(c) => {
            let name = c
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let hint = read_vault_hint(routes, &name).await;
            let managed = c.get("managed").and_then(Value::as_bool).unwrap_or(false);
            Some(json!({"name": name, "hint": hint, "managed": managed}))
        }
        None => None,
    };
    let identity = account
        .get("identity")
        .and_then(Value::as_object)
        .map(|id| {
            let uid = id
                .get("uid")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let name = id
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            json!({"uid": uid, "name": name})
        });
    let app_id = account
        .get("appId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    let command_chat = account
        .get("commandChat")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    let pairing_code = account
        .get("pairing")
        .and_then(Value::as_object)
        .and_then(|p| p.get("code"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    let router_id = global_router_conversation_id(routes, owner_id).await;

    let data = json!({
        "channel": channel,
        "enabled": account.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "appId": app_id,
        "identity": identity.unwrap_or(Value::Null),
        "commandChat": command_chat,
        "status": {
            "state": status.get("state").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("disabled"),
            "detail": status.get("detail").and_then(Value::as_str).unwrap_or(""),
            "updatedAtMs": status.get("updatedAtMs").and_then(Value::as_i64).unwrap_or(0),
            "connectedAtMs": status.get("connectedAtMs").cloned().unwrap_or(Value::Null),
        },
        "credential": credential.unwrap_or(Value::Null),
        "pairingCode": pairing_code,
        "login": login_view,
        "routerConversationId": router_id,
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

// ── Thread list & thread config write ─────────────────────────────────

async fn handle_thread_page(
    routes: &NativeRoutes,
    channel: &str,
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
    let cursor = query_param(query, "cursor").unwrap_or_default();
    if cursor.chars().count() > 512 {
        return channel_error(
            method,
            "invalid_cursor",
            "cursor is too long",
            path,
            request_id,
        );
    }
    let prefix = format!("u{owner_id}/thread/");
    let scope = format!("{prefix}{channel}:");
    let start = if cursor.is_empty() {
        String::new()
    } else {
        let candidate = format!("{prefix}{cursor}");
        if !candidate.starts_with(&scope) {
            return channel_error(
                method,
                "invalid_cursor",
                "The cursor belongs to another channel",
                path,
                request_id,
            );
        }
        candidate
    };

    let rows = match store_list(routes, &scope, &start, "", THREAD_PAGE_LIMIT).await {
        Ok(rows) => rows,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let account = match store_get(routes, &format!("u{owner_id}/account/{channel}")).await {
        Ok((acc, _)) => acc,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        match thread_view(val, account.as_ref()) {
            Ok(view) => items.push(view),
            Err(msg) => {
                return channel_error(method, "invalid_thread", &msg, path, request_id);
            }
        }
    }
    let next_cursor = if rows.len() == THREAD_PAGE_LIMIT {
        rows.last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": items, "nextCursor": next_cursor}),
        request_id,
    )
}

async fn handle_update_thread(
    routes: &NativeRoutes,
    channel: &str,
    raw_thread_key: &str,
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
        Some(&["mode", "replyPolicy", "note"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return v4_bad_request(method, &detail, path, request_id);
        }
    };
    let key = match parse_thread_key(raw_thread_key) {
        Ok(k) if k.channel == channel => k,
        Ok(_) => {
            return channel_error(
                method,
                "invalid_thread",
                &format!("Not a {channel} thread key"),
                path,
                request_id,
            );
        }
        Err(msg) => return channel_error(method, "invalid_thread", msg, path, request_id),
    };

    let mode_update: Option<Option<String>> = match parsed.get("mode") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) if CONFIGURABLE_MODES.contains(&s.as_str()) => Some(Some(s.clone())),
        Some(_) => {
            return channel_error(
                method,
                "invalid_mode",
                "mode must be one of ['watch', 'mentions', 'ignore']",
                path,
                request_id,
            );
        }
    };
    let reply_policy_update: Option<Option<String>> = match parsed.get("replyPolicy") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) if REPLY_POLICIES.contains(&s.as_str()) => Some(Some(s.clone())),
        Some(_) => {
            return channel_error(
                method,
                "invalid_reply_policy",
                "reply_policy must be one of ['auto', 'draft', 'notify', 'never']",
                path,
                request_id,
            );
        }
    };
    let note_update: Option<String> = match parsed.get("note") {
        None => None,
        Some(Value::Null) => Some(String::new()),
        Some(Value::String(s)) if s.chars().count() <= OWNER_NOTE_MAX_CHARS => {
            Some(s.trim().to_owned())
        }
        Some(_) => {
            return channel_error(
                method,
                "invalid_note",
                &format!("A note is text of at most {OWNER_NOTE_MAX_CHARS} characters"),
                path,
                request_id,
            );
        }
    };

    let account = match store_get(routes, &format!("u{owner_id}/account/{channel}")).await {
        Ok((acc, _)) => acc,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let storage_key = format!("u{owner_id}/thread/{}", key.canonical);

    let saved = loop {
        let (current, version) = match store_get(routes, &storage_key).await {
            Ok(pair) => pair,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        let mut next = match &current {
            Some(existing) => existing.clone(),
            None => {
                let mut base = Map::new();
                base.insert("key".to_owned(), Value::String(key.canonical.clone()));
                base.insert("kind".to_owned(), Value::String(key.kind.to_owned()));
                base.insert("title".to_owned(), Value::String(String::new()));
                base.insert("mode".to_owned(), Value::Null);
                base.insert("replyPolicy".to_owned(), Value::Null);
                base.insert("subscribers".to_owned(), Value::Array(Vec::new()));
                base.insert("watermark".to_owned(), Value::Null);
                base.insert("sinceMs".to_owned(), Value::Null);
                base.insert("lastEventAtMs".to_owned(), Value::Null);
                base
            }
        };
        let before = effective_mode(&key, Some(&next), account.as_ref());
        if let Some(ref m) = mode_update {
            next.insert(
                "mode".to_owned(),
                m.as_ref()
                    .map(|s| Value::String(s.clone()))
                    .unwrap_or(Value::Null),
            );
        }
        if let Some(ref rp) = reply_policy_update {
            next.insert(
                "replyPolicy".to_owned(),
                rp.as_ref()
                    .map(|s| Value::String(s.clone()))
                    .unwrap_or(Value::Null),
            );
        }
        if let Some(ref n) = note_update {
            next.insert("note".to_owned(), Value::String(n.clone()));
        }
        let after = effective_mode(&key, Some(&next), account.as_ref());
        if before == "ignore" && after != "ignore" {
            next.insert("watermark".to_owned(), Value::Null);
            next.insert("sinceMs".to_owned(), Value::from(now_millis()));
        }
        if after != before {
            next.insert("modeChangedAtMs".to_owned(), Value::from(now_millis()));
        }
        if current.as_ref() == Some(&next) {
            break next;
        }
        match store_put(routes, &storage_key, next.clone(), version).await {
            Ok(_) => break next,
            Err(err) if err.code == "database_conflict" => continue,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    };

    match thread_view(&saved, account.as_ref()) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(msg) => channel_error(method, "invalid_thread", &msg, path, request_id),
    }
}

// ── Outbox & Audit reads ──────────────────────────────────────────────

fn outbox_item_view(
    record: &Map<String, Value>,
    thread_title: &str,
) -> Result<Value, &'static str> {
    let state = record.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        state,
        "draft" | "queued" | "sending" | "sent" | "failed" | "unknown" | "discarded"
    ) {
        return Err("Stored outbox item has an unknown state");
    }
    let id = record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let thread = record
        .get("thread")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let text = record
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let empty_map = Map::new();
    let origin = record
        .get("origin")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let approval_code: String = id
        .chars()
        .skip(2)
        .take(APPROVAL_CODE_LEN)
        .collect::<String>()
        .to_ascii_uppercase();

    let mut attachments_out = Vec::new();
    if let Some(atts) = record.get("attachments").and_then(Value::as_array) {
        for (idx, att) in atts.iter().enumerate() {
            let Some(aobj) = att.as_object() else {
                continue;
            };
            let mut item = Map::new();
            item.insert("index".to_owned(), Value::from(idx));
            item.insert(
                "name".to_owned(),
                aobj.get("name")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            item.insert(
                "type".to_owned(),
                aobj.get("type")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            item.insert(
                "size".to_owned(),
                Value::from(aobj.get("size").and_then(Value::as_i64).unwrap_or(0)),
            );
            item.insert(
                "sha256".to_owned(),
                aobj.get("sha256")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            item.insert(
                "kind".to_owned(),
                aobj.get("kind")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            item.insert(
                "renditionOf".to_owned(),
                aobj.get("renditionOf").cloned().unwrap_or(Value::Null),
            );
            item.insert(
                "state".to_owned(),
                Value::String(
                    aobj.get("state")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("pending")
                        .to_owned(),
                ),
            );
            item.insert(
                "error".to_owned(),
                aobj.get("error").cloned().unwrap_or(Value::Null),
            );
            if let Some(conf) = aobj.get("confirmation").filter(|v| match v {
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::String(s) => !s.is_empty(),
                Value::Object(o) => !o.is_empty(),
                Value::Array(a) => !a.is_empty(),
                _ => true,
            }) {
                item.insert("confirmation".to_owned(), conf.clone());
            }
            if let Some(proj) = aobj
                .get("source")
                .and_then(Value::as_object)
                .and_then(|s| s.get("project"))
                .filter(|v| match v {
                    Value::Null => false,
                    Value::String(s) => !s.is_empty(),
                    _ => true,
                })
            {
                item.insert("project".to_owned(), proj.clone());
            }
            attachments_out.push(Value::Object(item));
        }
    }

    let mut out = Map::new();
    if thread.starts_with("wechat:") {
        if state == "sent" {
            out.insert(
                "deliveryEvidence".to_owned(),
                Value::String("acceptance_unverified".to_owned()),
            );
        } else if state == "unknown" {
            out.insert(
                "deliveryEvidence".to_owned(),
                Value::String("delivery_unconfirmed".to_owned()),
            );
        }
    }
    out.insert("id".to_owned(), Value::String(id));
    out.insert("thread".to_owned(), Value::String(thread));
    out.insert(
        "threadTitle".to_owned(),
        Value::String(thread_title.to_owned()),
    );
    out.insert("text".to_owned(), Value::String(text));
    out.insert(
        "replyTo".to_owned(),
        record.get("replyTo").cloned().unwrap_or(Value::Null),
    );
    out.insert("state".to_owned(), Value::String(state.to_owned()));
    out.insert(
        "origin".to_owned(),
        json!({
            "kind": origin.get("kind").and_then(Value::as_str).unwrap_or("tool"),
            "conversationId": origin.get("conversationId").and_then(Value::as_str).unwrap_or(""),
            "turnId": origin.get("turnId").and_then(Value::as_str).unwrap_or(""),
        }),
    );
    out.insert(
        "createdAtMs".to_owned(),
        Value::from(
            record
                .get("createdAtMs")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        ),
    );
    out.insert(
        "updatedAtMs".to_owned(),
        Value::from(
            record
                .get("updatedAtMs")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        ),
    );
    out.insert(
        "externalId".to_owned(),
        record.get("externalId").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "error".to_owned(),
        record.get("error").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "errorDetail".to_owned(),
        record.get("errorDetail").cloned().unwrap_or(Value::Null),
    );
    out.insert("attachments".to_owned(), Value::Array(attachments_out));
    out.insert("approvalCode".to_owned(), Value::String(approval_code));
    out.insert(
        "authority".to_owned(),
        Value::String(
            record
                .get("authority")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("nonhuman")
                .to_owned(),
        ),
    );
    out.insert(
        "decision".to_owned(),
        record.get("decision").cloned().unwrap_or(Value::Null),
    );
    Ok(Value::Object(out))
}

async fn hydrate_thread_titles(
    routes: &NativeRoutes,
    owner_id: i64,
    items: &[Map<String, Value>],
) -> Result<HashMap<String, String>, RouteStorageError> {
    let mut titles = HashMap::new();
    for item in items {
        let Some(thread_str) = item.get("thread").and_then(Value::as_str) else {
            continue;
        };
        if titles.contains_key(thread_str) {
            continue;
        }
        let title = if let Ok(tk) = parse_thread_key(thread_str) {
            let (rec, _) =
                store_get(routes, &format!("u{owner_id}/thread/{}", tk.canonical)).await?;
            rec.and_then(|m| m.get("title").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_default()
        } else {
            String::new()
        };
        titles.insert(thread_str.to_owned(), title);
    }
    Ok(titles)
}

fn sqlite_outbox_read_scope(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    (routes.store.bound_sqlite_owner().is_some()
        && principal.is_some_and(|actor| actor.tenant_id.is_some()))
    .then(|| {
        v4_forbidden(
            method,
            "SQLite channel outbox reads require the default tenant",
            path,
            request_id,
        )
    })
}

async fn handle_outbox(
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
    if let Some(refusal) = sqlite_outbox_read_scope(routes, method, path, principal, request_id) {
        return refusal;
    }
    let raw_channel = query_param(query, "channel").unwrap_or_default();
    let trimmed_channel = raw_channel.trim();
    let channel_filter = if trimmed_channel.is_empty() {
        None
    } else {
        match match_channel_name(trimmed_channel) {
            Some(ch) => Some(ch),
            None => {
                return channel_error(
                    method,
                    "invalid_channel",
                    &known_channels_error_text(),
                    path,
                    request_id,
                );
            }
        }
    };
    let prefix = match channel_filter {
        Some(ch) => format!("u{owner_id}/outbox-active/{ch}:"),
        None => format!("u{owner_id}/outbox-active/"),
    };
    let rows = match store_scan(routes, &prefix).await {
        Ok(rows) => rows,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut active_items: Vec<Map<String, Value>> = Vec::new();
    for row in &rows {
        let Some(item_id) = row
            .get("value")
            .and_then(Value::as_object)
            .and_then(|v| v.get("itemId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen.insert(item_id.to_owned()) {
            continue;
        }
        let (item_opt, _) = match store_get(routes, &format!("u{owner_id}/outbox/{item_id}")).await
        {
            Ok(pair) => pair,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        if let Some(item) = item_opt {
            let state = item.get("state").and_then(Value::as_str).unwrap_or("");
            if !matches!(state, "sent" | "discarded") {
                active_items.push(item);
            }
        }
    }
    let titles = match hydrate_thread_titles(routes, owner_id, &active_items).await {
        Ok(t) => t,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut views = Vec::with_capacity(active_items.len());
    for item in &active_items {
        let thread_str = item.get("thread").and_then(Value::as_str).unwrap_or("");
        let title = titles.get(thread_str).map(String::as_str).unwrap_or("");
        match outbox_item_view(item, title) {
            Ok(v) => views.push(v),
            Err(msg) => {
                return channel_error(method, "invalid_outbox_item", msg, path, request_id);
            }
        }
    }
    v4_conditional_read_response(method, headers, &json!({"items": views}), request_id)
}

async fn store_delete_quietly(routes: &NativeRoutes, key: &str, expected_version: i64) {
    let Ok(suffix) = random_hex(16) else {
        return;
    };
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(CHANNELS_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key.to_owned()));
    payload.insert("expected_version".to_owned(), Value::from(expected_version));
    let _ = routes
        .command(
            "record.delete",
            payload,
            Some(format!("channels-del:{suffix}")),
        )
        .await;
}

async fn handle_discard_outbox(
    routes: &NativeRoutes,
    item_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let outbox_key = format!("u{owner_id}/outbox/{item_id}");
    let updated_item = loop {
        let (item_opt, version) = match store_get(routes, &outbox_key).await {
            Ok(pair) => pair,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        let Some(mut item) = item_opt else {
            return channel_error(
                method,
                "not_found",
                "Outbox item not found",
                path,
                request_id,
            );
        };
        let state = item
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if state == "discarded" {
            break item;
        }
        if !matches!(state.as_str(), "draft" | "queued" | "failed") {
            return channel_error(
                method,
                "invalid_state",
                &format!("Item in state {state} may already be sent; it cannot be discarded"),
                path,
                request_id,
            );
        }
        let now = now_millis();
        item.insert("state".to_owned(), Value::String("discarded".to_owned()));
        item.insert("updatedAtMs".to_owned(), Value::from(now));
        item.insert(
            "decision".to_owned(),
            json!({
                "kind": "discarded",
                "by": "owner_settings",
                "atMs": now,
                "turnId": "",
            }),
        );

        match store_put(routes, &outbox_key, item.clone(), version).await {
            Ok(_) => {
                // Best-effort unindex from active outbox index matching `ChannelStore._unindex_active`.
                if let Some(thread) = item.get("thread").and_then(Value::as_str) {
                    let active_prefix = format!("u{owner_id}/outbox-active/{thread}/");
                    if let Ok(rows) = store_scan(routes, &active_prefix).await {
                        for row in rows {
                            let matches_item = row
                                .get("value")
                                .and_then(Value::as_object)
                                .and_then(|v| v.get("itemId"))
                                .and_then(Value::as_str)
                                == Some(item_id);
                            if matches_item {
                                if let Some(k) = row.get("key").and_then(Value::as_str) {
                                    let ver =
                                        row.get("version").and_then(Value::as_i64).unwrap_or(0);
                                    store_delete_quietly(routes, k, ver).await;
                                }
                            }
                        }
                    }
                }
                break item;
            }
            Err(error) if error.code == "database_conflict" => continue,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    };

    let titles =
        match hydrate_thread_titles(routes, owner_id, std::slice::from_ref(&updated_item)).await {
            Ok(t) => t,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
    let thread_str = updated_item
        .get("thread")
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = titles.get(thread_str).map(String::as_str).unwrap_or("");
    match outbox_item_view(&updated_item, title) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(msg) => channel_error(method, "invalid_outbox_item", msg, path, request_id),
    }
}

/// P4 explicit owner-confirmed retry of an `unknown` or `failed` outbox item
/// (`POST /api/v4/channels/outbox/{item_id}/retry`).
async fn handle_retry_outbox(
    routes: &NativeRoutes,
    item_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("conversations") {
        return v4_forbidden(
            method,
            "Missing required scope: conversations",
            path,
            request_id,
        );
    }
    let outbox_key = format!("u{owner_id}/outbox/{item_id}");
    let updated_item = loop {
        let (item_opt, version) = match store_get(routes, &outbox_key).await {
            Ok(pair) => pair,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        let Some(item) = item_opt else {
            return channel_error(
                method,
                "not_found",
                "Outbox item not found",
                path,
                request_id,
            );
        };
        let now = now_millis();
        match outbox::transition_retry_unknown(&Value::Object(item.clone()), now, "owner_settings")
        {
            Ok(None) => break item,
            Ok(Some(next)) => match store_put(routes, &outbox_key, next.clone(), version).await {
                Ok(_) => break next,
                Err(error) if error.code == "database_conflict" => continue,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            },
            Err(err) => {
                let code = err
                    .code()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("invalid_state");
                return channel_error(method, code, &err.message, path, request_id);
            }
        }
    };

    // Ensure the active index entry exists so the supervisor picks it up immediately.
    if let Some(thread) = updated_item.get("thread").and_then(Value::as_str) {
        let seq = updated_item
            .get("queueSeq")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let active_key = format!("u{owner_id}/outbox-active/{thread}/{seq:020}-{item_id}");
        let mut idx = Map::new();
        idx.insert("itemId".to_owned(), Value::String(item_id.to_owned()));
        let _ = store_put(routes, &active_key, idx, 0).await;
    }
    routes.channel_outbox_wake().notify_one();

    let titles =
        match hydrate_thread_titles(routes, owner_id, std::slice::from_ref(&updated_item)).await {
            Ok(t) => t,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
    let thread_str = updated_item
        .get("thread")
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = titles.get(thread_str).map(String::as_str).unwrap_or("");
    match outbox_item_view(&updated_item, title) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(msg) => channel_error(method, "invalid_outbox_item", msg, path, request_id),
    }
}

fn resolve_inbound_owner_hint(
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
) -> Result<Option<i64>, &'static str> {
    if let Some(raw) = query_param(query, "owner_id").or_else(|| {
        headers
            .get("x-tofu-owner-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    }) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed
                .parse::<i64>()
                .ok()
                .filter(|&id| id > 0)
                .map(Some)
                .ok_or("owner_id must be a positive integer");
        }
    }
    Ok(require_owner_id(principal))
}

#[allow(clippy::too_many_arguments)]
async fn handle_feishu_inbound(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner_hint = match resolve_inbound_owner_hint(query, headers, principal) {
        Ok(hint) => hint,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    match feishu_bridge::handle_inbound_event(routes, owner_hint, headers, body).await {
        Ok(Some(challenge)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"challenge": challenge}),
            request_id,
        ),
        Ok(None) => v4_json_response(method, StatusCode::OK, &json!({"ok": true}), request_id),
        Err((400, msg)) => v4_bad_request(method, &msg, path, request_id),
        Err((401, msg)) => v4_problem_with_code(
            method,
            StatusCode::UNAUTHORIZED,
            "auth_failed",
            &msg,
            path,
            request_id,
        ),
        Err((403, msg)) => v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "channel_inbound_auth_unconfigured",
            &msg,
            path,
            request_id,
        ),
        Err((status, msg)) => {
            eprintln!(
                "[channels] inbound_event_failed channel=feishu status={status} request_id={request_id} owner_hint={owner_hint:?} detail={msg}"
            );
            v4_internal_error(method, "Inbound event processing failed", path, request_id)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_webhook_inbound(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner_hint = match resolve_inbound_owner_hint(query, headers, principal) {
        Ok(hint) => hint,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    match webhook_bridge::handle_inbound_event(routes, owner_hint, headers, body).await {
        Ok(ingested) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"ok": true, "ingested": ingested}),
            request_id,
        ),
        Err((400, msg)) => v4_bad_request(method, &msg, path, request_id),
        Err((401, msg)) => v4_problem_with_code(
            method,
            StatusCode::UNAUTHORIZED,
            "auth_failed",
            &msg,
            path,
            request_id,
        ),
        Err((403, msg)) => v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "channel_inbound_auth_unconfigured",
            &msg,
            path,
            request_id,
        ),
        Err((status, msg)) => {
            eprintln!(
                "[channels] inbound_event_failed channel=webhook status={status} request_id={request_id} owner_hint={owner_hint:?} detail={msg}"
            );
            v4_internal_error(method, "Inbound event processing failed", path, request_id)
        }
    }
}

fn decode_base64_bytes(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0;
    while i + 1 < vals.len() {
        let a = vals[i];
        let b = vals[i + 1];
        out.push((a << 2) | (b >> 4));
        if i + 2 < vals.len() {
            let c = vals[i + 2];
            out.push((b << 4) | (c >> 2));
            if i + 3 < vals.len() {
                let d = vals[i + 3];
                out.push((c << 6) | d);
            }
        }
        i += 4;
    }
    Some(out)
}

fn attachment_bytes_response(method: &Method, bytes: Vec<u8>, mime: &str) -> Response<BoxBody> {
    let len = bytes.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    if let Ok(val) = HeaderValue::from_str(mime) {
        resp.headers_mut().insert(CONTENT_TYPE, val);
    }
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    resp.headers_mut().insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    resp.headers_mut()
        .insert(CONTENT_DISPOSITION, HeaderValue::from_static("inline"));
    resp.headers_mut().insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// Read one queued workspace attachment without following the final symlink.
/// The canonical file must stay under the project or data root and remain
/// strictly below the shared channel attachment size limit.
fn read_workspace_attachment(file: &Path, roots: &[PathBuf]) -> Option<Vec<u8>> {
    use std::io::Read;

    let limit = u64::try_from(attachments::size_below_bytes())
        .ok()?
        .checked_sub(1)?;
    let max_usize = usize::try_from(limit).ok()?;
    let opened = open_workspace_attachment(file, roots, limit)?;
    let mut bytes = Vec::new();
    opened
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > max_usize {
        return None;
    }
    Some(bytes)
}

#[cfg(unix)]
fn open_workspace_attachment(file: &Path, roots: &[PathBuf], limit: u64) -> Option<std::fs::File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let opened = std::fs::File::from(open(file, file_flags, Mode::empty()).ok()?);
    let meta = opened.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let canonical = file.canonicalize().ok()?;
    let (canon_root, rel) = roots
        .iter()
        .filter_map(|root| root.canonicalize().ok())
        .find_map(|root| {
            Some((
                root.clone(),
                canonical.strip_prefix(&root).ok()?.to_path_buf(),
            ))
        })?;
    let segments: Vec<&std::ffi::OsStr> = rel
        .components()
        .map(|comp| match comp {
            Component::Normal(seg) => Some(seg),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let (leaf, parents) = segments.split_last()?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut cur = std::fs::File::from(open(&canon_root, dir_flags, Mode::empty()).ok()?);
    for seg in parents {
        cur = std::fs::File::from(openat(&cur, *seg, dir_flags, Mode::empty()).ok()?);
    }
    let verified = std::fs::File::from(openat(&cur, *leaf, file_flags, Mode::empty()).ok()?);
    let verified_meta = verified.metadata().ok()?;
    if !verified_meta.is_file()
        || verified_meta.dev() != meta.dev()
        || verified_meta.ino() != meta.ino()
    {
        return None;
    }
    Some(opened)
}

#[cfg(not(unix))]
fn open_workspace_attachment(file: &Path, roots: &[PathBuf], limit: u64) -> Option<std::fs::File> {
    let metadata = std::fs::symlink_metadata(file).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return None;
    }
    let canonical = file.canonicalize().ok()?;
    if !roots
        .iter()
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| canonical.starts_with(root))
    {
        return None;
    }
    let opened = std::fs::File::open(&canonical).ok()?;
    let meta = opened.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    Some(opened)
}

async fn handle_outbox_attachment(
    routes: &NativeRoutes,
    item_id: &str,
    index: usize,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Some(refusal) = sqlite_outbox_read_scope(routes, method, path, principal, request_id) {
        return Some(refusal);
    }
    let outbox_key = format!("u{owner_id}/outbox/{item_id}");
    let item = match store_get(routes, &outbox_key).await {
        Ok((Some(val), _)) => val,
        Ok((None, _)) => {
            return Some(channel_error(
                method,
                "not_found",
                "No original image at that position of the outbox item",
                path,
                request_id,
            ));
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let records = item
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(record) = records.get(index).and_then(Value::as_object) else {
        return Some(channel_error(
            method,
            "not_found",
            "No original image at that position of the outbox item",
            path,
            request_id,
        ));
    };
    if record.get("kind").and_then(Value::as_str) != Some("image")
        || !record.get("renditionOf").is_none_or(Value::is_null)
    {
        return Some(channel_error(
            method,
            "not_found",
            "No original image at that position of the outbox item",
            path,
            request_id,
        ));
    }
    let Some(source) = record.get("source").and_then(Value::as_object) else {
        return Some(channel_error(
            method,
            "attachment_unavailable",
            &format!(
                "{} has no readable source",
                record.get("name").and_then(Value::as_str).unwrap_or("")
            ),
            path,
            request_id,
        ));
    };
    #[cfg(unix)]
    if source.contains_key("path")
        && (source.contains_key("worker")
            || source.contains_key("project")
            || registered_workspace::is_conversation_source(&item["origin"], source))
    {
        let worker = source.contains_key("worker");
        let personal = principal.is_some_and(|actor| actor.tenant_id.is_none());
        let explicit_project = source.contains_key("project");
        let result = match (worker, explicit_project, personal) {
            (true, _, true) => {
                registered_workspace::read_worker(routes, owner_id, &item["origin"], source, record)
                    .await
            }
            (true, _, false) => Err(registered_workspace::UNKNOWN_WORKER),
            (false, true, true) => {
                registered_workspace::read(routes, owner_id, source, record).await
            }
            (false, false, true) => {
                registered_workspace::read_conversation(
                    routes,
                    owner_id,
                    &item["origin"],
                    source,
                    record,
                )
                .await
            }
            (false, _, false) => Err("attachment_project_unknown"),
        };
        return Some(match result {
            Ok((bytes, mime)) => attachment_bytes_response(method, bytes, &mime),
            Err(code) => {
                let name = record.get("name").and_then(Value::as_str).unwrap_or("");
                let detail = match code {
                    registered_workspace::UNKNOWN_WORKER => {
                        "The attachment's Worker checkout is no longer registered to its Coordinator".to_owned()
                    }
                    "attachment_project_unknown" => {
                        "The attachment's project is not registered under this owner".to_owned()
                    }
                    "attachment_changed" => {
                        format!("{name} changed after it was queued; send it again")
                    }
                    _ => format!("{name} is not a readable registered workspace file"),
                };
                channel_error(method, code, &detail, path, request_id)
            }
        });
    }
    if let Some(raw_path) = source.get("path").and_then(Value::as_str) {
        let file = PathBuf::from(raw_path);
        let roots = vec![routes.project_root(), routes.data_dir()];
        let bytes =
            match crate::spawn_blocking(move || read_workspace_attachment(&file, &roots)).await {
                Ok(Some(bytes)) => bytes,
                _ => {
                    return Some(channel_error(
                        method,
                        "attachment_unavailable",
                        &format!(
                            "{} is not a readable workspace file",
                            record.get("name").and_then(Value::as_str).unwrap_or("")
                        ),
                        path,
                        request_id,
                    ))
                }
            };
        let expected_sha = record.get("sha256").and_then(Value::as_str).unwrap_or("");
        if !expected_sha.is_empty() && sha256_hex(&bytes) != expected_sha {
            return Some(channel_error(
                method,
                "attachment_changed",
                &format!(
                    "{} changed after it was queued; send it again",
                    record.get("name").and_then(Value::as_str).unwrap_or("")
                ),
                path,
                request_id,
            ));
        }
        let mime = record
            .get("type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("application/octet-stream");
        return Some(attachment_bytes_response(method, bytes, mime));
    }
    let Some(artifact_id) = source.get("artifact").and_then(Value::as_str) else {
        return Some(channel_error(
            method,
            "attachment_unavailable",
            &format!(
                "{} has no readable source",
                record.get("name").and_then(Value::as_str).unwrap_or("")
            ),
            path,
            request_id,
        ));
    };
    let expected_conv = source
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let missing_artifact = || {
        channel_error(
            method,
            "attachment_not_found",
            &format!("Artifact {artifact_id} is not a published artifact of this conversation"),
            path,
            request_id,
        )
    };
    let mut art_payload = Map::new();
    art_payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    art_payload.insert("user_id".to_owned(), Value::from(owner_id));
    art_payload.insert("include_content".to_owned(), Value::Bool(true));
    let art_row = match routes.query("artifact.get", art_payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Some(missing_artifact()),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let art_conv = art_row.get("conv_id").and_then(Value::as_str).unwrap_or("");
    if art_conv.is_empty() || (!expected_conv.is_empty() && art_conv != expected_conv) {
        return Some(missing_artifact());
    }
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(art_conv.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Object(_)) => {}
        Ok(_) => return Some(missing_artifact()),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
    let (bytes, actual_sha) = if source.get("store").and_then(Value::as_str) == Some("asset") {
        let Some(mime @ ("image/png" | "image/jpeg" | "image/gif")) =
            record.get("type").and_then(Value::as_str)
        else {
            return Some(missing_artifact());
        };
        let max_bytes = if mime == "image/gif" {
            let bound = tofu_channels_router::channels::attachments::size_below_bytes();
            let Ok(limit) = usize::try_from(bound.saturating_sub(1)) else {
                return Some(missing_artifact());
            };
            Some(limit)
        } else {
            None
        };
        let mime = mime.to_owned();
        let expected_conv = expected_conv.to_owned();
        let result = crate::spawn_blocking(move || {
            tofu_core_utils::artifacts::decode_published_image(
                &Value::Object(art_row),
                owner_id,
                &expected_conv,
                &mime,
                max_bytes,
            )
        })
        .await;
        let Ok(Ok(image)) = result else {
            return Some(missing_artifact());
        };
        (image.bytes, image.sha256)
    } else {
        let raw_content = art_row.get("content").and_then(Value::as_str).unwrap_or("");
        let b64 = raw_content
            .split_once(";base64,")
            .map_or(raw_content, |(_, rest)| rest);
        let Some(bytes) = decode_base64_bytes(b64) else {
            return Some(channel_error(
                method,
                "attachment_unavailable",
                &format!(
                    "{} uses an unsupported artifact encoding",
                    record.get("name").and_then(Value::as_str).unwrap_or("")
                ),
                path,
                request_id,
            ));
        };
        let sha256 = sha256_hex(&bytes);
        (bytes, sha256)
    };
    let expected_sha = record.get("sha256").and_then(Value::as_str).unwrap_or("");
    if actual_sha != expected_sha {
        return Some(channel_error(
            method,
            "attachment_changed",
            &format!(
                "{} changed after it was queued; send it again",
                record.get("name").and_then(Value::as_str).unwrap_or("")
            ),
            path,
            request_id,
        ));
    }
    let mime = record
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");
    Some(attachment_bytes_response(method, bytes, mime))
}

async fn handle_audit(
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
    if let Some(refusal) = sqlite_outbox_read_scope(routes, method, path, principal, request_id) {
        return refusal;
    }
    let raw_channel = query_param(query, "channel").unwrap_or_default();
    let Some(channel) = match_channel_name(raw_channel.trim()) else {
        return channel_error(
            method,
            "invalid_channel",
            &known_channels_error_text(),
            path,
            request_id,
        );
    };
    let before = query_param(query, "before").unwrap_or_default();
    if before.chars().count() > 512 {
        return channel_error(
            method,
            "invalid_cursor",
            "The cursor is not valid",
            path,
            request_id,
        );
    }
    let prefix = format!("u{owner_id}/audit/{channel}/");
    let before_key = format!("{prefix}{}", if before.is_empty() { "~" } else { &before });
    let rows = match store_list(routes, &prefix, "", &before_key, AUDIT_PAGE_LIMIT).await {
        Ok(rows) => rows,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(item_id) = row
            .get("value")
            .and_then(Value::as_object)
            .and_then(|v| v.get("itemId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let (item_opt, _) = match store_get(routes, &format!("u{owner_id}/outbox/{item_id}")).await
        {
            Ok(pair) => pair,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        if let Some(item) = item_opt {
            items.push(item);
        }
    }
    let titles = match hydrate_thread_titles(routes, owner_id, &items).await {
        Ok(t) => t,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut views = Vec::with_capacity(items.len());
    for item in &items {
        let thread_str = item.get("thread").and_then(Value::as_str).unwrap_or("");
        let title = titles.get(thread_str).map(String::as_str).unwrap_or("");
        match outbox_item_view(item, title) {
            Ok(v) => views.push(v),
            Err(msg) => {
                return channel_error(method, "invalid_outbox_item", msg, path, request_id);
            }
        }
    }
    let next_before = if rows.len() == AUDIT_PAGE_LIMIT {
        rows.last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": views, "nextBefore": next_before}),
        request_id,
    )
}

// ── Wave 6 Channel Account Writes & Outbox Approve ────────────────────

fn channel_label(channel: &str) -> String {
    registry::lookup(channel)
        .map(|spec| spec.label)
        .unwrap_or_else(|| channel.to_owned())
}

fn bot_vault_entry_name(owner_id: i64, channel: &str) -> String {
    let kind = if channel == "wechat" {
        "token"
    } else {
        "secret"
    };
    format!("channel.u{owner_id}.{channel}.{kind}")
}

fn github_vault_entry_name(owner_id: i64) -> String {
    format!("channel.u{owner_id}.github.token")
}

fn new_pairing_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let bytes = crate::routes::fernet::random_bytes(8).unwrap_or_else(|_| vec![0u8; 8]);
    let chars: String = bytes
        .iter()
        .map(|&b| ALPHABET[(b as usize) % ALPHABET.len()] as char)
        .collect();
    format!("{}-{}", &chars[..4], &chars[4..8])
}

fn validate_channel_text_field(
    map: &Map<String, Value>,
    name: &str,
    limit: usize,
) -> Result<String, String> {
    let Some(Value::String(raw)) = map.get(name) else {
        return Err(format!("{name} must be a non-empty value without spaces"));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || raw.chars().count() > limit || trimmed.chars().any(char::is_whitespace)
    {
        return Err(format!("{name} must be a non-empty value without spaces"));
    }
    Ok(trimmed.to_owned())
}

fn normalize_github_api_base_url(val: &Value) -> Result<String, String> {
    if val.is_null() {
        return Ok(DEFAULT_GITHUB_API_BASE.to_owned());
    }
    let raw_text = match val {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let text = raw_text.trim().trim_end_matches('/').to_owned();
    let Ok(parsed) = url::Url::parse(&text) else {
        return Err(
            "apiBaseUrl must be an https URL, for example https://github.example.com/api/v3"
                .to_owned(),
        );
    };
    if parsed.scheme() != "https"
        || parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "apiBaseUrl must be an https URL, for example https://github.example.com/api/v3"
                .to_owned(),
        );
    }
    Ok(text)
}

async fn render_bot_account_view(
    routes: &NativeRoutes,
    owner_id: i64,
    channel: &str,
    account: &Map<String, Value>,
) -> Value {
    let empty_map = Map::new();
    let status = account
        .get("status")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let credential = match account.get("credential").and_then(Value::as_object) {
        Some(c) => {
            let name = c
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let hint = read_vault_hint(routes, &name).await;
            let managed = c.get("managed").and_then(Value::as_bool).unwrap_or(false);
            Some(json!({"name": name, "hint": hint, "managed": managed}))
        }
        None => None,
    };
    let identity = account
        .get("identity")
        .and_then(Value::as_object)
        .map(|ident| {
            json!({
                "uid": ident.get("uid").and_then(Value::as_str).unwrap_or(""),
                "name": ident.get("name").and_then(Value::as_str).unwrap_or(""),
            })
        });
    let login_view = match account.get("login").and_then(Value::as_object) {
        None => Value::Null,
        Some(login) if login.is_empty() => Value::Null,
        Some(login) => {
            let state = login
                .get("state")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("failed");
            let qr_data_uri = if state == "waiting" {
                login
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .and_then(crate::routes::mobile::qr_png_data_uri)
                    .map(Value::String)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            json!({
                "state": state,
                "qrDataUri": qr_data_uri,
                "detail": login.get("detail").and_then(Value::as_str).unwrap_or(""),
            })
        }
    };
    let router_id = global_router_conversation_id(routes, owner_id).await;
    let pairing_code = account
        .get("pairing")
        .and_then(Value::as_object)
        .and_then(|p| p.get("code"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    json!({
        "channel": channel,
        "enabled": account.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "appId": account.get("appId").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| Value::String(s.to_owned())).unwrap_or(Value::Null),
        "identity": identity.unwrap_or(Value::Null),
        "commandChat": account.get("commandChat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| Value::String(s.to_owned())).unwrap_or(Value::Null),
        "status": {
            "state": status.get("state").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("disabled"),
            "detail": status.get("detail").and_then(Value::as_str).unwrap_or(""),
            "updatedAtMs": status.get("updatedAtMs").and_then(Value::as_i64).unwrap_or(0),
            "connectedAtMs": status.get("connectedAtMs").cloned().unwrap_or(Value::Null),
        },
        "credential": credential.unwrap_or(Value::Null),
        "pairingCode": pairing_code,
        "login": login_view,
        "routerConversationId": router_id,
    })
}

async fn render_github_account_view(
    routes: &NativeRoutes,
    owner_id: i64,
    account: &Map<String, Value>,
) -> Value {
    let empty_map = Map::new();
    let status = account
        .get("status")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let poll = account
        .get("poll")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let credential = match account.get("credential").and_then(Value::as_object) {
        Some(c) => {
            let name = c
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let hint = read_vault_hint(routes, &name).await;
            let managed = c.get("managed").and_then(Value::as_bool).unwrap_or(false);
            Some(json!({"name": name, "hint": hint, "managed": managed}))
        }
        None => None,
    };
    let api_base = account
        .get("apiBaseUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GITHUB_API_BASE)
        .to_owned();
    let web_base = github_web_base_url(&api_base);
    let router_id = global_router_conversation_id(routes, owner_id).await;
    let identity = match account.get("identity") {
        Some(v) if !v.is_null() => v.clone(),
        _ => Value::Null,
    };
    json!({
        "channel": "github",
        "enabled": account.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "identity": identity,
        "status": {
            "state": status.get("state").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("disabled"),
            "detail": status.get("detail").and_then(Value::as_str).unwrap_or(""),
            "updatedAtMs": status.get("updatedAtMs").and_then(Value::as_i64).unwrap_or(0),
            "connectedAtMs": status.get("connectedAtMs").cloned().unwrap_or(Value::Null),
        },
        "credential": credential.unwrap_or(Value::Null),
        "apiBaseUrl": api_base,
        "webBaseUrl": web_base,
        "poll": {
            "intervalS": poll.get("intervalS").cloned().unwrap_or(Value::Null),
            "lastPollAtMs": poll.get("lastAtMs").cloned().unwrap_or(Value::Null),
            "nextPollAtMs": poll.get("nextAtMs").cloned().unwrap_or(Value::Null),
        },
        "repoRules": github_repo_rules_view(account),
        "routerConversationId": router_id,
    })
}

async fn handle_approve_outbox(
    routes: &NativeRoutes,
    item_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let outbox_key = format!("u{owner_id}/outbox/{item_id}");
    let item = match store_get(routes, &outbox_key).await {
        Ok((Some(val), _)) => val,
        Ok((None, _)) => {
            return Some(channel_error(
                method,
                "not_found",
                "Outbox item not found",
                path,
                request_id,
            ));
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let state = item.get("state").and_then(Value::as_str).unwrap_or("");
    match state {
        // A draft approval needs the resident channel outbox executor.
        "draft" => Some(channel_runtime_unavailable(method, path, request_id)),
        "queued" | "sending" | "unknown" | "sent" => {
            // If the owning channel account is enabled, let Python kick() if needed for non-sent states.
            if state != "sent" {
                if let Some(thread_str) = item.get("thread").and_then(Value::as_str) {
                    if let Ok(parsed) = parse_thread_key(thread_str) {
                        let acct_key = format!("u{owner_id}/account/{}", parsed.channel);
                        if let Ok((Some(acct), _)) = store_get(routes, &acct_key).await {
                            if acct
                                .get("enabled")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                            {
                                return Some(channel_runtime_unavailable(method, path, request_id));
                            }
                        }
                    }
                }
            }
            let titles =
                match hydrate_thread_titles(routes, owner_id, std::slice::from_ref(&item)).await {
                    Ok(t) => t,
                    Err(error) => {
                        return Some(v4_storage_problem(method, &error, path, request_id, false));
                    }
                };
            let thread_str = item.get("thread").and_then(Value::as_str).unwrap_or("");
            let title = titles.get(thread_str).map(String::as_str).unwrap_or("");
            match outbox_item_view(&item, title) {
                Ok(view) => Some(v4_json_response(method, StatusCode::OK, &view, request_id)),
                Err(msg) => Some(channel_error(
                    method,
                    "invalid_outbox_item",
                    msg,
                    path,
                    request_id,
                )),
            }
        }
        other => Some(channel_error(
            method,
            "invalid_state",
            &format!("Only drafts can be approved (state {other})"),
            path,
            request_id,
        )),
    }
}

async fn handle_bot_account_update(
    routes: &NativeRoutes,
    channel: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("admin") {
        return Some(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    const BOT_FIELDS: &[&str] = &[
        "enabled",
        "appId",
        "secret",
        "credentialName",
        "pair",
        "login",
    ];
    let parsed = match parse_json_body(body, headers, false, true, Some(BOT_FIELDS)) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    for flag in ["enabled", "pair", "login"] {
        if let Some(v) = parsed.get(flag) {
            if !v.is_boolean() {
                return Some(channel_error(
                    method,
                    "invalid_update",
                    &format!("{flag} must be a boolean"),
                    path,
                    request_id,
                ));
            }
        }
    }
    let label = channel_label(channel);
    if channel == "wechat"
        && (parsed.contains_key("appId")
            || parsed.contains_key("secret")
            || parsed.contains_key("pair"))
    {
        return Some(channel_error(
            method,
            "invalid_update",
            "微信 binds its bot and owner by the ClawBot QR login; use login",
            path,
            request_id,
        ));
    }
    if channel != "wechat" && parsed.contains_key("login") {
        return Some(channel_error(
            method,
            "invalid_update",
            &format!("{label} binds its owner by pairing; use pair"),
            path,
            request_id,
        ));
    }
    if channel == "wechat"
        && parsed
            .get("credentialName")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    {
        return Some(channel_error(
            method,
            "invalid_update",
            "微信 bot tokens come only from the ClawBot QR login",
            path,
            request_id,
        ));
    }

    let enabled_opt = parsed.get("enabled").and_then(Value::as_bool);
    let login_opt = parsed.get("login").and_then(Value::as_bool);

    let key = format!("u{owner_id}/account/{channel}");
    let (account_opt, _) = match store_get(routes, &key).await {
        Ok(pair) => pair,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let account = account_opt.unwrap_or_default();
    let was_enabled = account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut app_id: Option<String> = account
        .get("appId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if parsed.contains_key("appId") {
        if was_enabled && enabled_opt != Some(false) {
            return Some(channel_error(
                method,
                "invalid_update",
                &format!("Disable the {label} account before changing its app ID"),
                path,
                request_id,
            ));
        }
        let app_id_limit = if channel == "webhook" { 512 } else { 128 };
        match validate_channel_text_field(&parsed, "appId", app_id_limit) {
            Ok(v) => {
                if channel == "webhook" {
                    let allow_loopback_for_test =
                        cfg!(test) && routes.test_webhook_loopback_allowed();
                    if let Err(err) =
                        platforms::webhook_validate_target_url(&v, allow_loopback_for_test)
                    {
                        return Some(channel_error(
                            method,
                            "invalid_update",
                            &err.message,
                            path,
                            request_id,
                        ));
                    }
                    if !allow_loopback_for_test {
                        if let Err(detail) =
                            crate::routes::http_client::validate_public_fetch_url_async(
                                &v,
                                Some("TOFU_WEBHOOK_ALLOW_HOSTS"),
                            )
                            .await
                        {
                            return Some(channel_error(
                                method,
                                "invalid_update",
                                &detail,
                                path,
                                request_id,
                            ));
                        }
                    }
                }
                app_id = Some(v);
            }
            Err(msg) => {
                return Some(channel_error(
                    method,
                    "invalid_update",
                    &msg,
                    path,
                    request_id,
                ));
            }
        }
    }

    // Credential validation & resolution.
    // `cred_update`: None = UNSET, Some(None) = clear, Some(Some((name, managed))) = set.
    let mut cred_update: Option<Option<(String, bool)>> = None;
    let mut pasted_secret: Option<String> = None;
    let mut resolved_secret: Option<String> = None;
    let own_vault_name = bot_vault_entry_name(owner_id, channel);

    if parsed.contains_key("secret") {
        match validate_channel_text_field(&parsed, "secret", 255) {
            Ok(s) => {
                pasted_secret = Some(s.clone());
                resolved_secret = Some(s);
                cred_update = Some(Some((own_vault_name.clone(), true)));
            }
            Err(msg) => {
                return Some(channel_error(
                    method,
                    "invalid_update",
                    &msg,
                    path,
                    request_id,
                ));
            }
        }
    } else if let Some(cn_val) = parsed.get("credentialName") {
        if cn_val.is_null() {
            cred_update = Some(None);
        } else {
            let raw_name = cn_val.as_str().unwrap_or("");
            let entry = match crate::routes::fernet::vault_normalize_name(raw_name) {
                Ok(n) => n,
                Err(msg) => {
                    return Some(channel_error(
                        method,
                        "invalid_update",
                        &msg,
                        path,
                        request_id,
                    ));
                }
            };
            if (entry.starts_with("skill.") || entry.starts_with("channel."))
                && entry != own_vault_name
            {
                return Some(channel_error(
                    method,
                    "invalid_update",
                    "That credential vault entry is reserved",
                    path,
                    request_id,
                ));
            }
            let cfg = routes.config_dir();
            let entry_clone = entry.clone();
            let secret_opt = crate::spawn_blocking(move || {
                crate::routes::fernet::vault_get_entry(&cfg, &entry_clone)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
            let Some(sec) = secret_opt.filter(|s| !s.is_empty()) else {
                return Some(channel_error(
                    method,
                    "credential_missing",
                    &format!("No credential vault entry named {entry}"),
                    path,
                    request_id,
                ));
            };
            resolved_secret = Some(sec);
            let managed = entry == own_vault_name;
            cred_update = Some(Some((entry, managed)));
        }
    }

    let current_cred = account.get("credential").and_then(Value::as_object);
    let has_credential = match &cred_update {
        None => current_cred
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        Some(opt) => opt.is_some(),
    };
    if enabled_opt == Some(true) && login_opt != Some(true) {
        if !matches!(channel, "wechat" | "telegram") && app_id.is_none() {
            return Some(channel_error(
                method,
                "invalid_update",
                &format!("Enter the {label} app ID before enabling the account"),
                path,
                request_id,
            ));
        }
        if channel != "webhook" && !has_credential {
            return Some(channel_error(
                method,
                "credential_missing",
                &format!("Add the {label} secret before enabling the account"),
                path,
                request_id,
            ));
        }
    }

    if channel == "wechat" {
        if login_opt == Some(false) {
            wechat::cancel_login(routes, owner_id);
        }
        if login_opt == Some(true) {
            return Some(wechat::start_login(routes, method, path, request_id, owner_id).await);
        }
    }

    // Verify platform credentials with one live probe before persisting to
    // the vault or account record (C12/C14).
    let config_dir = routes.config_dir();
    if channel == "qq" {
        if let (Some(sec), Some(aid)) = (resolved_secret.as_deref(), app_id.as_deref()) {
            let endpoints = routes.qq_endpoints_override();
            if let Err(err) =
                qq_bridge::probe_credentials(aid, sec, Some(&config_dir), endpoints.as_ref()).await
            {
                let (code, detail) = match err {
                    qq_bridge::QQProbeError::AuthFailed(detail) => ("auth_failed", detail),
                    qq_bridge::QQProbeError::Unavailable(detail) => ("qq_unavailable", detail),
                };
                return Some(channel_error(method, code, &detail, path, request_id));
            }
        }
    } else if channel == "feishu" {
        if let (Some(sec), Some(aid)) = (resolved_secret.as_deref(), app_id.as_deref()) {
            let endpoints = routes.feishu_endpoints_override();
            if let Err(err) =
                feishu_bridge::probe_credentials(aid, sec, Some(&config_dir), endpoints.as_ref())
                    .await
            {
                let (code, detail) = match err {
                    feishu_bridge::FeishuProbeError::AuthFailed(detail) => ("auth_failed", detail),
                    feishu_bridge::FeishuProbeError::Unavailable(detail) => {
                        ("feishu_unavailable", detail)
                    }
                };
                return Some(channel_error(method, code, &detail, path, request_id));
            }
        }
    } else if channel == "telegram" {
        if let Some(sec) = resolved_secret.as_deref() {
            let endpoints = routes.telegram_endpoints_override();
            match telegram_bridge::probe_credentials(sec, Some(&config_dir), endpoints.as_ref())
                .await
            {
                Ok(handle) => {
                    if app_id.is_none() {
                        app_id = Some(handle);
                    }
                }
                Err(err) => {
                    let (code, detail) = match err {
                        telegram_bridge::TelegramProbeError::AuthFailed(detail) => {
                            ("auth_failed", detail)
                        }
                        telegram_bridge::TelegramProbeError::Unavailable(detail) => {
                            ("telegram_unavailable", detail)
                        }
                    };
                    return Some(channel_error(method, code, &detail, path, request_id));
                }
            }
        }
    }

    if let Some(sec) = pasted_secret {
        let cfg = config_dir.clone();
        let name = own_vault_name.clone();
        let note = format!("{label} bot channel secret (Tofu owner {owner_id})");
        let save_res = crate::spawn_blocking(move || {
            crate::routes::fernet::vault_set_entry(&cfg, &name, &sec, Some(&note))
        })
        .await;
        if !matches!(save_res, Ok(Ok(_))) {
            return Some(v4_internal_error(
                method,
                "Failed to store the channel secret",
                path,
                request_id,
            ));
        }
    }

    let moment = now_millis();
    let credential = cred_update
        .as_ref()
        .and_then(Option::as_ref)
        .map(|(name, managed)| json!({"name":name,"managed":managed}));
    let pairing_code = if parsed.get("pair").and_then(Value::as_bool) == Some(true)
        || resolved_secret.is_some()
        || enabled_opt == Some(true)
    {
        new_pairing_code()
    } else {
        String::new()
    };
    let mut saved_account = None;
    for _ in 0..4 {
        let (cur_opt, version) = match store_get(routes, &key).await {
            Ok(pair) => pair,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let current = cur_opt.unwrap_or_default();
        let plan = tofu_channels_router::channels::platforms::bots_apply_update(&json!({
            "current": current,
            "channel": channel,
            "update": parsed,
            "app_id": app_id,
            "has_credential": cred_update.is_some(),
            "credential": credential,
            "has_secret": resolved_secret.is_some(),
            "pairing_code": pairing_code,
            "moment_ms": moment,
        }));
        let Some(next) = plan
            .ok()
            .and_then(|plan| plan["account"].as_object().cloned())
        else {
            return Some(v4_internal_error(
                method,
                "Invalid bot account update",
                path,
                request_id,
            ));
        };
        match store_put(routes, &key, next.clone(), version).await {
            Ok(_) => {
                saved_account = Some(next);
                break;
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    let Some(saved_account) = saved_account else {
        let error = RouteStorageError::new(
            "database_conflict",
            "The channel account changed during this update",
            false,
            None,
            None,
        );
        return Some(v4_storage_problem(method, &error, path, request_id, false));
    };
    routes.channel_supervisor_wake().notify_one();

    if let (Some(cu), Some(prev)) = (&cred_update, current_cred) {
        let prev_managed = prev
            .get("managed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prev_name = prev.get("name").and_then(Value::as_str).unwrap_or("");
        let changed_or_cleared = match cu {
            None => true,
            Some((new_name, _)) => new_name != prev_name,
        };
        if prev_managed && !prev_name.is_empty() && changed_or_cleared {
            let cfg = config_dir;
            let del_name = prev_name.to_owned();
            let _ = crate::spawn_blocking(move || {
                let _ = crate::routes::fernet::vault_delete_entry(&cfg, &del_name);
            })
            .await;
        }
    }

    let view = render_bot_account_view(routes, owner_id, channel, &saved_account).await;
    Some(v4_json_response(method, StatusCode::OK, &view, request_id))
}

async fn handle_github_account_update(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("admin") {
        return Some(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    const GH_FIELDS: &[&str] = &[
        "enabled",
        "token",
        "credentialName",
        "apiBaseUrl",
        "repoRules",
    ];
    let parsed = match parse_json_body(body, headers, false, true, Some(GH_FIELDS)) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let repo_rules_update = match parsed.get("repoRules") {
        None => None,
        Some(raw_rules) => {
            match tofu_channels_router::channels::github::normalize_repo_rules(raw_rules) {
                Ok(rules) => Some(rules),
                Err(err) => {
                    return Some(channel_error(
                        method,
                        "invalid_update",
                        &err.message,
                        path,
                        request_id,
                    ));
                }
            }
        }
    };
    let enabled_opt = match parsed.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Some(channel_error(
                method,
                "invalid_update",
                "enabled must be a boolean",
                path,
                request_id,
            ));
        }
    };

    let key = format!("u{owner_id}/account/github");
    let (account_opt, account_version) = match store_get(routes, &key).await {
        Ok(pair) => pair,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let account = account_opt.unwrap_or_default();
    let was_enabled = account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut api_base = account
        .get("apiBaseUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GITHUB_API_BASE)
        .to_owned();
    let previous_api_base = api_base.clone();
    if let Some(raw_base) = parsed.get("apiBaseUrl") {
        if was_enabled && enabled_opt != Some(false) {
            return Some(channel_error(
                method,
                "invalid_update",
                "Disable the GitHub account before changing its API base URL",
                path,
                request_id,
            ));
        }
        match normalize_github_api_base_url(raw_base) {
            Ok(url) => api_base = url,
            Err(msg) => {
                return Some(channel_error(
                    method,
                    "invalid_update",
                    &msg,
                    path,
                    request_id,
                ));
            }
        }
    }

    let own_vault_name = github_vault_entry_name(owner_id);
    let mut cred_update: Option<Option<(String, bool)>> = None;
    let mut token: Option<String> = None;

    if let Some(tok_val) = parsed.get("token") {
        let Some(raw) = tok_val.as_str() else {
            return Some(channel_error(
                method,
                "invalid_update",
                "token must be a GitHub personal access token",
                path,
                request_id,
            ));
        };
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || raw.chars().count() > 255
            || trimmed.chars().any(char::is_whitespace)
        {
            return Some(channel_error(
                method,
                "invalid_update",
                "token must be a GitHub personal access token",
                path,
                request_id,
            ));
        }
        token = Some(trimmed.to_owned());
        cred_update = Some(Some((own_vault_name.clone(), true)));
    } else if let Some(cn_val) = parsed.get("credentialName") {
        if cn_val.is_null() {
            cred_update = Some(None);
        } else {
            let raw_name = cn_val.as_str().unwrap_or("");
            let entry = match crate::routes::fernet::vault_normalize_name(raw_name) {
                Ok(n) => n,
                Err(msg) => {
                    return Some(channel_error(
                        method,
                        "invalid_update",
                        &msg,
                        path,
                        request_id,
                    ));
                }
            };
            if (entry.starts_with("skill.") || entry.starts_with("channel."))
                && entry != own_vault_name
                && !(github_managed_entry(&own_vault_name, &entry)
                    && account
                        .get("credential")
                        .and_then(|credential| credential["name"].as_str())
                        == Some(entry.as_str()))
            {
                return Some(channel_error(
                    method,
                    "invalid_update",
                    "That credential vault entry is reserved",
                    path,
                    request_id,
                ));
            }
            let Some(t) = read_github_credential(routes, &entry).await else {
                return Some(channel_error(
                    method,
                    "credential_missing",
                    &format!("No credential vault entry named {entry}"),
                    path,
                    request_id,
                ));
            };
            token = Some(t);
            let managed = github_managed_entry(&own_vault_name, &entry);
            cred_update = Some(Some((entry, managed)));
        }
    }

    if enabled_opt == Some(true) && matches!(cred_update, Some(None)) {
        return Some(channel_error(
            method,
            "invalid_update",
            "The account cannot be enabled without a credential",
            path,
            request_id,
        ));
    }

    let current_cred = account.get("credential").and_then(Value::as_object);
    let current_name = current_cred
        .and_then(|credential| credential.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    if let Some(execution) = routes.task_execution().cloned() {
        let changed_base = api_base != previous_api_base;
        if changed_base && cred_update.is_none() {
            if enabled_opt == Some(true) {
                return Some(channel_error(
                    method,
                    "credential_missing",
                    "Select a credential for the new GitHub API URL",
                    path,
                    request_id,
                ));
            }
            // A stored token was verified for the previous API URL.
            cred_update = Some(None);
        }
        if token.is_none() && enabled_opt == Some(true) {
            if let Some(name) = current_name {
                token = read_github_credential(routes, name).await;
            }
            if token.is_none() {
                return Some(channel_error(
                    method,
                    "credential_missing",
                    "Add a GitHub token before enabling the account",
                    path,
                    request_id,
                ));
            }
        }
        if enabled_opt.is_none()
            && !changed_base
            && cred_update.is_none()
            && repo_rules_update.is_none()
        {
            let view = render_github_account_view(routes, owner_id, &account).await;
            return Some(v4_json_response(method, StatusCode::OK, &view, request_id));
        }
        return Some(
            commit_github_account_update(
                routes,
                method,
                path,
                request_id,
                owner_id,
                &key,
                account_version,
                account,
                enabled_opt,
                changed_base,
                parsed.contains_key("token"),
                api_base,
                cred_update,
                repo_rules_update,
                token,
                execution,
            )
            .await,
        );
    }

    if token.is_none()
        && (enabled_opt == Some(true) || parsed.contains_key("apiBaseUrl"))
        && cred_update.is_none()
    {
        if let Some(cur_name) = current_name {
            token = read_github_credential(routes, cur_name).await;
        }
        if enabled_opt == Some(true) && token.is_none() {
            return Some(channel_error(
                method,
                "credential_missing",
                "Add a GitHub token before enabling the account",
                path,
                request_id,
            ));
        }
    }

    let pure_repo_rules = repo_rules_update.is_some()
        && token.is_none()
        && enabled_opt.is_none()
        && !parsed.contains_key("apiBaseUrl")
        && cred_update.is_none();
    if token.is_some() || (!pure_repo_rules && (was_enabled || enabled_opt == Some(true))) {
        return Some(channel_error(
            method,
            "github_unavailable",
            "Token probing and supervisor sessions require the native channel runtime",
            path,
            request_id,
        ));
    }

    // Safe disabled -> disabled update (or pure repoRules update) with no GitHub network probe.
    let moment = now_millis();
    let mut saved_account = Map::new();
    for _ in 0..4 {
        let (cur_opt, version) = match store_get(routes, &key).await {
            Ok(pair) => pair,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let mut next = cur_opt.unwrap_or_default();
        if !pure_repo_rules
            && next
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            return Some(channel_runtime_unavailable(method, path, request_id));
        }
        if parsed.contains_key("apiBaseUrl") {
            let stored = if api_base == DEFAULT_GITHUB_API_BASE {
                Value::Null
            } else {
                Value::String(api_base.clone())
            };
            next.insert("apiBaseUrl".to_owned(), stored);
        }
        if let Some(ref rules) = repo_rules_update {
            next.insert("repoRules".to_owned(), Value::Array(rules.clone()));
        }
        if let Some(ref cu) = cred_update {
            match cu {
                None => {
                    next.insert("credential".to_owned(), Value::Null);
                }
                Some((name, managed)) => {
                    next.insert(
                        "credential".to_owned(),
                        json!({"name": name, "managed": managed}),
                    );
                }
            }
        }
        if enabled_opt == Some(false) {
            next.insert("enabled".to_owned(), Value::Bool(false));
            next.insert(
                "status".to_owned(),
                json!({
                    "state": "disabled",
                    "detail": "",
                    "updatedAtMs": moment,
                    "connectedAtMs": Value::Null,
                }),
            );
        }
        match store_put(routes, &key, next.clone(), version).await {
            Ok(_) => {
                saved_account = next;
                break;
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }

    if let (Some(cu), Some(prev)) = (&cred_update, current_cred) {
        let prev_managed = prev
            .get("managed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prev_name = prev.get("name").and_then(Value::as_str).unwrap_or("");
        let changed_or_cleared = match cu {
            None => true,
            Some((new_name, _)) => new_name != prev_name,
        };
        if prev_managed && !prev_name.is_empty() && changed_or_cleared {
            let cfg = routes.config_dir();
            let del_name = prev_name.to_owned();
            let _ = crate::spawn_blocking(move || {
                let _ = crate::routes::fernet::vault_delete_entry(&cfg, &del_name);
            })
            .await;
        }
    }

    let view = render_github_account_view(routes, owner_id, &saved_account).await;
    Some(v4_json_response(method, StatusCode::OK, &view, request_id))
}

async fn read_github_credential(routes: &NativeRoutes, name: &str) -> Option<String> {
    let config_dir = routes.config_dir();
    let name = name.to_owned();
    crate::spawn_blocking(move || crate::routes::fernet::vault_get_entry(&config_dir, &name))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .filter(|token| !token.is_empty())
}

fn github_managed_entry(base: &str, name: &str) -> bool {
    name == base
        || name
            .strip_prefix(base)
            .and_then(|suffix| suffix.strip_prefix('.'))
            .is_some_and(|version| {
                version.len() == 24
                    && version
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
}

#[allow(clippy::too_many_arguments)]
async fn commit_github_account_update(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    key: &str,
    version: i64,
    account: Map<String, Value>,
    enabled: Option<bool>,
    change_base: bool,
    pasted: bool,
    base: String,
    credential_update: Option<Option<(String, bool)>>,
    repo_rules_update: Option<Vec<Value>>,
    token: Option<String>,
    execution: crate::routes::execution::SharedTaskExecutionPort,
) -> Response<BoxBody> {
    let unavailable = || {
        channel_error(
            method,
            "github_unavailable",
            "The GitHub account update could not be verified or committed",
            path,
            request_id,
        )
    };
    let mut account = account;
    let previous = account.get("credential").cloned().unwrap_or(Value::Null);
    if change_base {
        account.remove("identity");
        account.remove("frontierAtMs");
        account.remove("poll");
    }
    let previous_name = previous["name"].as_str().unwrap_or("");
    let managed_base = github_vault_entry_name(owner);
    let staged = if pasted {
        let Ok(suffix) = random_hex(12) else {
            return unavailable();
        };
        Some(format!("{managed_base}.{suffix}"))
    } else {
        None
    };
    let credential = if let Some(staged) = staged.as_ref() {
        json!({"name": staged, "managed": true})
    } else if let Some(update) = credential_update.as_ref() {
        match update {
            Some((name, managed)) => {
                // A reserved managed entry can only be selected while it is
                // the current account pointer. After rotation it can be retired safely.
                if *managed && name != previous_name {
                    return channel_error(
                        method,
                        "invalid_update",
                        "That credential vault entry is reserved",
                        path,
                        request_id,
                    );
                }
                json!({"name": name, "managed": managed})
            }
            None => Value::Null,
        }
    } else {
        previous.clone()
    };
    let moment = now_millis();
    let must_write_credential = credential_update.is_some();
    let next = if let Some(token) = token.as_ref() {
        let mut update = Map::new();
        if let Some(enabled) = enabled {
            update.insert("enabled".into(), json!(enabled));
        }
        if change_base {
            update.insert("apiBaseUrl".into(), Value::Null);
        }
        if let Some(rules) = repo_rules_update.as_ref() {
            update.insert("repoRules".into(), Value::Array(rules.clone()));
        }
        let active_identity = account
            .get("identity")
            .and_then(|identity| identity["uid"].as_str())
            .filter(|_| {
                account.get("enabled").and_then(Value::as_bool) == Some(true)
                    && enabled != Some(false)
            })
            .map(str::to_owned);
        let plan = json!({
            "current": account, "update": update, "api_base": base,
            "has_credential": true, "credential": credential, "moment_ms": moment,
        });
        let probe_token = token.clone();
        let verified = crate::spawn_blocking(move || {
            execution.prepare_github_account(owner, &probe_token, &plan)
        })
        .await;
        let Ok(Ok(value)) = verified else {
            return unavailable();
        };
        if let Some(code) = value["error"].as_str() {
            let detail = match code {
                "auth_failed" => "GitHub rejected the token",
                "token_unsupported" => "GitHub notifications require a personal access token (classic) with repo or notifications scope",
                "identity_unavailable" => "GitHub GET /user did not return an account identity",
                "rate_limited" => "GitHub rate limited the account verification",
                "invalid_update" => "The GitHub account update is invalid",
                _ => return unavailable(),
            };
            return channel_error(method, code, detail, path, request_id);
        }
        let Some(next) = value["account"].as_object().cloned() else {
            return unavailable();
        };
        let identity = next
            .get("identity")
            .and_then(|identity| identity["uid"].as_str());
        if identity.is_none_or(str::is_empty) {
            return unavailable();
        }
        if active_identity.is_some() && active_identity.as_deref() != identity {
            return channel_error(
                method,
                "invalid_update",
                "Disable the GitHub account before changing its identity",
                path,
                request_id,
            );
        }
        let verified = next.get("credential").unwrap_or(&Value::Null);
        if verified["name"] != credential["name"]
            || verified["managed"] != credential["managed"]
            || verified["verifiedFingerprint"] != sha256_hex(token.as_bytes())
        {
            return unavailable();
        }
        if let Some(staged) = staged.as_ref() {
            let cfg = routes.config_dir();
            let staged = staged.clone();
            let token = token.clone();
            let created = crate::spawn_blocking(move || {
                crate::routes::fernet::vault_create_entry_unique(
                    &cfg,
                    &staged,
                    &token,
                    Some("GitHub channel token"),
                )
            })
            .await;
            if !matches!(created, Ok(Ok(_))) {
                return unavailable();
            }
        }
        next
    } else {
        // Disabling and clearing need no credential verification and work even
        // while the provider is offline.
        let mut next = account;
        if change_base {
            next.insert(
                "apiBaseUrl".into(),
                if base == DEFAULT_GITHUB_API_BASE {
                    Value::Null
                } else {
                    json!(base)
                },
            );
        }
        if must_write_credential {
            next.insert("credential".into(), credential);
        }
        if let Some(rules) = repo_rules_update {
            next.insert("repoRules".into(), Value::Array(rules));
        }
        if enabled == Some(false) || (must_write_credential && next["credential"].is_null()) {
            next.insert("enabled".into(), json!(false));
            next.insert(
                "status".into(),
                json!({"state":"disabled","detail":"",
                "updatedAtMs":moment,"connectedAtMs":null}),
            );
        }
        next
    };
    let put = store_put(routes, key, next.clone(), version).await;
    if let Err(error) = put {
        if error.code == "database_conflict" {
            if let Some(staged) = staged {
                retire_github_credential(routes, staged).await;
            }
            return v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "database_conflict",
                "GitHub settings changed while this update was being verified",
                path,
                request_id,
            );
        }
        // A lost response can hide a successful CAS. Keep the uniquely staged
        // credential available until a later update proves it is retired.
        return v4_storage_problem(method, &error, path, request_id, false);
    }
    if previous["managed"] == true
        && github_managed_entry(&managed_base, previous_name)
        && next
            .get("credential")
            .and_then(|credential| credential["name"].as_str())
            != Some(previous_name)
    {
        retire_github_credential(routes, previous_name.into()).await;
    }
    routes.channel_supervisor_wake().notify_one();
    if let Some(execution) = routes.task_execution().cloned() {
        let _ = crate::spawn_blocking(move || execution.wake_channel_outbox(owner)).await;
    }
    let view = render_github_account_view(routes, owner, &next).await;
    v4_json_response(method, StatusCode::OK, &view, request_id)
}

async fn retire_github_credential(routes: &NativeRoutes, name: String) {
    let cfg = routes.config_dir();
    let _ =
        crate::spawn_blocking(move || crate::routes::fernet::vault_delete_entry(&cfg, &name)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_key_parser_matches_python_grammar() {
        let dx = parse_thread_key("dx:gid:123456").unwrap();
        assert_eq!(dx.channel, "dx");
        assert_eq!(dx.kind, "gid");
        assert_eq!(dx.canonical, "dx:gid:123456");

        let gh = parse_thread_key("GitHub:MyOrg/My_Repo#42").unwrap();
        assert_eq!(gh.channel, "github");
        assert_eq!(gh.kind, "issue");
        assert_eq!(gh.canonical, "github:myorg/my_repo#42");

        assert!(parse_thread_key("github:org/..#1").is_err());
        assert!(parse_thread_key("github:org/repo#0").is_err());

        let wc = parse_thread_key("wecom:uid:abcdef234567").unwrap();
        assert_eq!(wc.channel, "wecom");
        assert_eq!(wc.kind, "uid");
        assert!(parse_thread_key("wecom:uid:UPPER").is_err());
        assert!(parse_thread_key("wecom:uid:0189").is_err());
    }

    #[tokio::test]
    async fn inbound_500_returns_generic_detail_without_leaking_internal_message() {
        use crate::routes::ApiStoragePort;
        use http_body_util::BodyExt;
        use std::sync::Arc;

        const LEAK_SENTINEL: &str = "internal-sqlite-dsn://admin:s3cr3t@127.0.0.1/channels";

        struct FailingStore;
        impl ApiStoragePort for FailingStore {
            fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
                Err(RouteStorageError::new(
                    "database_internal",
                    LEAK_SENTINEL,
                    false,
                    None,
                    None,
                ))
            }

            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Err(RouteStorageError::new(
                    "database_internal",
                    LEAK_SENTINEL,
                    false,
                    None,
                    None,
                ))
            }
        }

        let routes = NativeRoutes::with_store(Arc::new(FailingStore));
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        for (path, body, req_id) in [
            (
                "/api/v4/channels/feishu/inbound",
                br#"{"type":"event_callback"}"#.as_slice(),
                "req-feishu-500",
            ),
            (
                "/api/v4/channels/webhook/inbound",
                br#"{"text":"hello"}"#.as_slice(),
                "req-webhook-500",
            ),
        ] {
            let resp = handle(
                &routes,
                &Method::POST,
                path,
                None,
                &headers,
                body,
                None,
                req_id,
            )
            .await
            .expect("inbound route handled");
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "{path}");
            let raw_bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let raw_text = String::from_utf8_lossy(&raw_bytes);
            assert!(
                !raw_text.contains(LEAK_SENTINEL) && !raw_text.contains("s3cr3t"),
                "{path} leaked internal error in body: {raw_text}"
            );
            let parsed: Value = serde_json::from_slice(&raw_bytes).unwrap();
            assert_eq!(parsed["code"], json!("internal_error"), "{path}");
            assert_eq!(
                parsed["detail"],
                json!("Inbound event processing failed"),
                "{path}"
            );
        }
    }

    #[test]
    fn read_workspace_attachment_rejects_symlink_and_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let valid = root.join("ok.png");
        std::fs::write(&valid, b"png-bytes").unwrap();
        assert_eq!(
            read_workspace_attachment(&valid, std::slice::from_ref(&root)),
            Some(b"png-bytes".to_vec())
        );

        let limit =
            u64::try_from(tofu_channels_router::channels::attachments::size_below_bytes()).unwrap();
        let oversized = root.join("oversized.png");
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len(limit)
            .unwrap();
        assert!(read_workspace_attachment(&oversized, std::slice::from_ref(&root)).is_none());

        #[cfg(unix)]
        {
            let link_inside = root.join("link.png");
            std::os::unix::fs::symlink(&valid, &link_inside).unwrap();
            assert_eq!(
                read_workspace_attachment(&link_inside, std::slice::from_ref(&root)),
                None
            );

            let secret = outside.join("secret.png");
            std::fs::write(&secret, b"secret").unwrap();
            let escape_dir = root.join("escape");
            std::os::unix::fs::symlink(&outside, &escape_dir).unwrap();
            assert_eq!(
                read_workspace_attachment(&escape_dir.join("secret.png"), &[root]),
                None
            );
        }
    }

    #[tokio::test]
    async fn read_vault_hint_rejects_symlink_fifo_and_oversize() {
        use crate::routes::{ApiStoragePort, RouteStorageError};
        use std::sync::Arc;

        struct NoopStore;
        impl ApiStoragePort for NoopStore {
            fn query(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let cfg_dir = data_dir.join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let routes = NativeRoutes::with_store(Arc::new(NoopStore)).with_data_dir(&data_dir);
        let vault = cfg_dir.join("credentials_vault.json");

        assert_eq!(read_vault_hint(&routes, "tok").await, "");
        std::fs::write(&vault, r#"{"entries":{"tok":{"hint":"sk-***9"}}}"#).unwrap();
        assert_eq!(read_vault_hint(&routes, "tok").await, "sk-***9");

        let prefix = r#"{"entries":{"tok":{"hint":"sk-***9"}},"pad":""#;
        let suffix = r#""}"#;
        std::fs::write(
            &vault,
            format!(
                "{prefix}{}{suffix}",
                "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len())
            ),
        )
        .unwrap();
        assert_eq!(read_vault_hint(&routes, "tok").await, "");

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside_vault.json");
            std::fs::write(&outside, r#"{"entries":{"tok":{"hint":"leak"}}}"#).unwrap();
            std::fs::remove_file(&vault).unwrap();
            std::os::unix::fs::symlink(&outside, &vault).unwrap();
            assert_eq!(read_vault_hint(&routes, "tok").await, "");

            std::fs::remove_file(&vault).unwrap();
            crate::test_fs_helpers::make_fifo(&vault);
            let got = crate::test_fs_helpers::run_async_no_fifo_block(
                &vault,
                false,
                "read_vault_hint FIFO",
                read_vault_hint(&routes, "tok"),
            )
            .await;
            assert_eq!(got, "");
        }
    }
}
