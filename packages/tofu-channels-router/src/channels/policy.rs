//! Deterministic channel policy: modes, reply policies, and C2 event classification.

use serde_json::{json, Value};

use crate::channels::contracts::channels_contract;
use crate::channels::model::{channel_has_traits, channel_trait_bool, ThreadKey};
use crate::channels::registry;
use crate::error::RpcError;

/// One eligible owner command-chat target resolved from live channel accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandChatTarget {
    pub channel: String,
    pub thread: String,
    pub connected: bool,
}

/// Select all healthy, enabled, identity-bound command chats across active
/// channels (`registry::active_channels()`), completely replacing legacy
/// single-channel or hardcoded `dx` lookups.
///
/// - Accounts that are disabled, missing `identity`, missing `commandChat`,
///   retired, or in terminal unhealthy states (`disabled`, `needs_login`,
///   `kicked`, `logged_out`, `runtime_unavailable`) are excluded.
/// - When one or more accounts are actively `connected`, returns all
///   `connected` command chats in deterministic registry order so autonomous
///   owner updates never stall behind a disconnected channel.
/// - Otherwise returns transiently `starting`/`disconnected` bound accounts so
///   outbox items still queue durably until the transport reconnects.
pub fn select_healthy_command_chats(accounts: &[(String, Value)]) -> Vec<CommandChatTarget> {
    let mut connected_targets: Vec<(usize, CommandChatTarget)> = Vec::new();
    let mut fallback_targets: Vec<(usize, CommandChatTarget)> = Vec::new();
    let active_order: Vec<String> = registry::active_channels()
        .into_iter()
        .filter(|spec| spec.command_chat)
        .map(|spec| spec.channel)
        .collect();

    for (channel, account) in accounts {
        let Some(order_idx) = active_order.iter().position(|c| c == channel) else {
            continue;
        };
        if account.get("enabled") != Some(&Value::Bool(true)) {
            continue;
        }
        if account
            .get("identity")
            .and_then(Value::as_object)
            .is_none_or(serde_json::Map::is_empty)
        {
            continue;
        }
        let Some(thread) = account
            .get("commandChat")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let state = account
            .pointer("/status/state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if matches!(
            state.as_str(),
            "disabled" | "needs_login" | "kicked" | "logged_out" | "runtime_unavailable"
        ) {
            continue;
        }
        let is_connected = state == "connected";
        let target = CommandChatTarget {
            channel: channel.clone(),
            thread: thread.to_owned(),
            connected: is_connected,
        };
        if is_connected {
            connected_targets.push((order_idx, target));
        } else {
            fallback_targets.push((order_idx, target));
        }
    }

    let mut chosen = if !connected_targets.is_empty() {
        connected_targets
    } else {
        fallback_targets
    };
    chosen.sort_by_key(|(idx, _)| *idx);
    let mut deduped: Vec<CommandChatTarget> = Vec::with_capacity(chosen.len());
    for (_, target) in chosen {
        if !deduped
            .iter()
            .any(|existing| existing.thread == target.thread)
        {
            deduped.push(target);
        }
    }
    deduped
}

pub fn is_command_chat(thread_str: &str, account: Option<&Value>) -> bool {
    account
        .and_then(|a| a.get("commandChat"))
        .and_then(Value::as_str)
        .map(|chat| chat == thread_str)
        .unwrap_or(false)
}

pub fn github_thread_repo(thread: &ThreadKey) -> Option<&str> {
    if thread.channel != "github" {
        return None;
    }
    thread.external_id.split_once('#').map(|(repo, _)| repo)
}

pub fn github_repo_rule<'a>(thread: &ThreadKey, account: Option<&'a Value>) -> Option<&'a Value> {
    let repo = github_thread_repo(thread)?;
    account?.get("repoRules")?.as_array()?.iter().find(|rule| {
        rule.get("repo")
            .and_then(Value::as_str)
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(repo))
    })
}

pub fn effective_mode(
    thread: &ThreadKey,
    record: Option<&Value>,
    account: Option<&Value>,
) -> String {
    if is_command_chat(&thread.as_str_repr(), account) {
        return "command".to_string();
    }
    if let Some(override_mode) = record
        .and_then(|r| r.get("mode"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return override_mode.to_string();
    }
    if let Some(repo_mode) = github_repo_rule(thread, account)
        .and_then(|rule| rule.get("mode"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return repo_mode.to_string();
    }
    channels_contract()["x-defaults"]["modeByKind"]
        .get(&thread.kind)
        .and_then(Value::as_str)
        .unwrap_or("mentions")
        .to_string()
}

pub fn effective_reply_policy_for(
    thread: &ThreadKey,
    record: Option<&Value>,
    account: Option<&Value>,
) -> String {
    if let Some(p) = record
        .and_then(|r| r.get("replyPolicy"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return p.to_string();
    }
    if let Some(repo_policy) = github_repo_rule(thread, account)
        .and_then(|rule| rule.get("replyPolicy"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return repo_policy.to_string();
    }
    channels_contract()["x-defaults"]["replyPolicy"]
        .as_str()
        .unwrap_or("draft")
        .to_string()
}

pub fn effective_reply_policy(record: Option<&Value>) -> String {
    if let Some(p) = record
        .and_then(|r| r.get("replyPolicy"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return p.to_string();
    }
    channels_contract()["x-defaults"]["replyPolicy"]
        .as_str()
        .unwrap_or("draft")
        .to_string()
}

pub fn owner_uid(account: Option<&Value>) -> String {
    account
        .and_then(|a| a.get("identity"))
        .and_then(|i| i.get("uid"))
        .map(|v| crate::util::py_str_or_empty(Some(v)))
        .unwrap_or_default()
}

pub fn has_command_chat(channel: &str) -> Result<bool, RpcError> {
    if !channel_has_traits(channel) {
        return Err(RpcError::key(format!("'{channel}'")));
    }
    Ok(channel_trait_bool(channel, "commandChat"))
}

pub fn classify_event(
    channel: &str,
    is_private: bool,
    sender_id: &str,
    sender_kind: &str,
    mentioned_ids: &[String],
    mentions_all: bool,
    reply_to_sender_id: &str,
    mode: &str,
    owner: &str,
    robot_chat: bool,
) -> Result<String, RpcError> {
    let disposition = classify_person(
        channel,
        is_private,
        sender_id,
        mentioned_ids,
        mentions_all,
        reply_to_sender_id,
        mode,
        owner,
        robot_chat,
    )?;
    if sender_kind != "user" && (disposition == "command" || disposition == "candidate") {
        return Ok("context".to_string());
    }
    Ok(disposition)
}

fn classify_person(
    channel: &str,
    is_private: bool,
    sender_id: &str,
    mentioned_ids: &[String],
    mentions_all: bool,
    reply_to_sender_id: &str,
    mode: &str,
    owner: &str,
    robot_chat: bool,
) -> Result<String, RpcError> {
    let owner_authored = !owner.is_empty() && sender_id == owner;
    if owner_authored {
        if !has_command_chat(channel)? {
            return Ok(if mode == "watch" {
                "candidate".to_string()
            } else {
                "context".to_string()
            });
        }
        return Ok(if mode == "command" {
            "command".to_string()
        } else {
            "context".to_string()
        });
    }
    if robot_chat {
        return Ok("context".to_string());
    }
    if mode == "command" || mode == "watch" {
        return Ok("candidate".to_string());
    }
    if mode == "mentions" {
        let mentions =
            !owner.is_empty() && (mentioned_ids.iter().any(|m| m == owner) || mentions_all);
        let replies = !owner.is_empty() && reply_to_sender_id == owner;
        if is_private || mentions || replies {
            return Ok("candidate".to_string());
        }
        return Ok("drop".to_string());
    }
    Err(RpcError::value(format!(
        "unclassifiable thread mode '{mode}'"
    )))
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.policy.is_command_chat" => {
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "result": is_command_chat(thread, payload.get("account")) }))
        }
        "channels.policy.effective_mode" => {
            let thread_str = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            let tk = ThreadKey::parse(thread_str)?;
            let mode = effective_mode(&tk, payload.get("record"), payload.get("account"));
            Ok(json!({ "mode": mode }))
        }
        "channels.policy.effective_reply_policy" => {
            let policy = match payload
                .get("thread")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                Some(thread_str) => {
                    let tk = ThreadKey::parse(thread_str)?;
                    effective_reply_policy_for(&tk, payload.get("record"), payload.get("account"))
                }
                None => effective_reply_policy(payload.get("record")),
            };
            Ok(json!({ "reply_policy": policy }))
        }
        "channels.policy.owner_uid" => Ok(json!({ "uid": owner_uid(payload.get("account")) })),
        "channels.policy.has_command_chat" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "has_command_chat": has_command_chat(channel)? }))
        }
        "channels.policy.classify" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let is_private = payload
                .get("is_private")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let sender_id = payload
                .get("sender_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let sender_kind = payload
                .get("sender_kind")
                .and_then(Value::as_str)
                .unwrap_or("user");
            let mentioned_ids: Vec<String> = payload
                .get("mentioned_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mentions_all = payload
                .get("mentions_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reply_to_sender_id = payload
                .get("reply_to_sender_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
            let owner = payload.get("owner").and_then(Value::as_str).unwrap_or("");
            let robot_chat = payload
                .get("robot_chat")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let disp = classify_event(
                channel,
                is_private,
                sender_id,
                sender_kind,
                &mentioned_ids,
                mentions_all,
                reply_to_sender_id,
                mode,
                owner,
                robot_chat,
            )?;
            Ok(json!({ "disposition": disp }))
        }
        _ => Err(RpcError::unknown_op(op)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_healthy_command_chats_prefers_connected_and_skips_retired_or_broken_accounts() {
        let accounts = vec![
            (
                "dx".to_owned(),
                json!({
                    "enabled": true,
                    "identity": {"uid": "dx1"},
                    "commandChat": "dx:uid:1",
                    "status": {"state": "connected"}
                }),
            ),
            (
                "wecom".to_owned(),
                json!({
                    "enabled": true,
                    "identity": {"uid": "wc1"},
                    "commandChat": "wecom:uid:abc",
                    "status": {"state": "needs_login"}
                }),
            ),
            (
                "qq".to_owned(),
                json!({
                    "enabled": true,
                    "identity": {"uid": "qq1"},
                    "commandChat": "qq:uid:xyz",
                    "status": {"state": "disconnected"}
                }),
            ),
            (
                "wechat".to_owned(),
                json!({
                    "enabled": true,
                    "identity": {"uid": "wx1"},
                    "commandChat": "wechat:uid:owner",
                    "status": {"state": "connected"}
                }),
            ),
            (
                "feishu".to_owned(),
                json!({
                    "enabled": true,
                    "identity": {"uid": "fs1"},
                    "commandChat": "feishu:uid:owner",
                    "status": {"state": "connected"}
                }),
            ),
        ];

        let selected = select_healthy_command_chats(&accounts);
        let threads: Vec<&str> = selected.iter().map(|t| t.thread.as_str()).collect();
        assert_eq!(
            threads,
            vec!["wechat:uid:owner", "feishu:uid:owner"],
            "retired dx, needs_login wecom, and disconnected qq must not shadow connected wechat/feishu"
        );
        assert!(selected.iter().all(|t| t.connected));

        // When no channel is actively connected, transiently disconnected bound
        // channels remain eligible fallback targets so outbox items queue safely.
        let fallback_only = vec![
            (
                "wecom".to_owned(),
                json!({
                    "enabled": true,
                    "identity": {"uid": "wc1"},
                    "commandChat": "wecom:uid:abc",
                    "status": {"state": "kicked"}
                }),
            ),
            (
                "wechat".to_owned(),
                json!({
                    "enabled": true,
                    "identity": {"uid": "wx1"},
                    "commandChat": "wechat:uid:owner",
                    "status": {"state": "disconnected"}
                }),
            ),
        ];
        let fallback = select_healthy_command_chats(&fallback_only);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].thread, "wechat:uid:owner");
        assert!(!fallback[0].connected);
    }
}
