use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::engine::storage_v2::active_human_steers;
use crate::engine::tools::coordination_runtime::{
    record_list, record_list_all, CoordinationContext,
};
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

use super::*;

pub(super) fn channel_role_gate(role: SessionRole, is_send: bool) -> Result<bool, ToolRun> {
    match role {
        SessionRole::GlobalRouterL0 => Ok(false),
        SessionRole::ProjectCoordinatorL1 | SessionRole::AttendedCoordinator if is_send => {
            // Coordinators may only send directly to the owner's command chat.
            Ok(true)
        }
        SessionRole::ProjectCoordinatorL1 | SessionRole::AttendedCoordinator => {
            Err(ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "{:?} is not permitted to manage external channels; only GlobalRouterL0 may inspect or configure channels",
                    role
                ),
            })
        }
        SessionRole::Unspecified => Err(ToolRun::RefusedBeforeEntry {
            reason: "SessionRole::Unspecified is not permitted to access external channels; explicit GlobalRouterL0 (or coordinator command-chat send) role is required".into(),
        }),
        SessionRole::TaskWorkerL2 | SessionRole::Watchdog => Err(ToolRun::RefusedBeforeEntry {
            reason: format!("{:?} is not permitted to access external channels", role),
        }),
    }
}

pub(super) fn default_channel_thread_doc(
    key: &tofu_channels_router::channels::model::ThreadKey,
) -> Map<String, Value> {
    let mut doc = Map::new();
    doc.insert("key".into(), json!(key.as_str_repr()));
    doc.insert("kind".into(), json!(key.kind));
    doc.insert("title".into(), json!(""));
    doc.insert("mode".into(), Value::Null);
    doc.insert("replyPolicy".into(), Value::Null);
    doc.insert("subscribers".into(), json!([]));
    doc.insert("watermark".into(), Value::Null);
    doc.insert("sinceMs".into(), Value::Null);
    doc.insert("lastEventAtMs".into(), Value::Null);
    doc.insert("outboxSeq".into(), json!(0));
    doc
}

/// Server-derived channel authority and review confinement context resolved from
/// durable Turn records in storage (never from LLM-supplied tool arguments).
#[derive(Debug, Clone)]
pub(super) struct ChannelTurnContext {
    pub(super) authority: &'static str,
    pub(super) review_event_ids: Vec<String>,
    pub(super) review_threads: Vec<String>,
    pub(super) owner_turn_id: Option<String>,
    pub(super) owner_texts: Vec<String>,
}

fn fetch_turn_with_projection(cc: &CoordinationContext<'_>, turn_id: &str) -> Option<Value> {
    let trimmed = turn_id.trim();
    if trimmed.is_empty() || cc.storage.conversation_id.trim().is_empty() {
        return None;
    }
    let payload = json!({
        "conversation_id": cc.storage.conversation_id,
        "user_id": cc.storage.owner_user_id,
        "turn_id": trimmed,
        "include_projection": true,
    });
    cc.storage
        .client
        .query("turn.get", payload.as_object(), None, None)
        .ok()
        .filter(Value::is_object)
}

fn is_genuine_owner_turn(turn: &Value, owner_user_id: u64) -> bool {
    if !matches!(
        tofu_core_utils::turn_contracts::check_require_human_turn(turn, true),
        Ok(false)
    ) {
        return false;
    }
    ["user_id", "owner_user_id"]
        .iter()
        .all(|key| match turn.get(*key) {
            None | Some(Value::Null) => true,
            Some(v) => v.as_u64() == Some(owner_user_id),
        })
}

fn extract_human_turn_text(turn: &Value) -> Option<String> {
    match turn.pointer("/projection/content") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.to_owned()),
        Some(Value::Array(blocks)) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter(|b| {
                    b.get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t == "text" || t == "input_text")
                })
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

fn collect_channel_review_from_origin(
    origin: &Value,
    review_event_ids: &mut Vec<String>,
    review_threads: &mut Vec<String>,
    seen_events: &mut HashSet<String>,
    seen_threads: &mut HashSet<String>,
) -> bool {
    if origin.get("initiator").and_then(Value::as_str) != Some("channel") {
        return false;
    }
    if let Some(channel) = origin.get("channel") {
        if let Some(eids) = channel.get("eventIds").and_then(Value::as_array) {
            for ev in eids {
                let Some(s) = ev.as_str() else {
                    continue;
                };
                if let Ok((tk, _)) = tofu_channels_router::channels::model::parse_event_id(s) {
                    if seen_events.insert(s.to_owned()) {
                        review_event_ids.push(s.to_owned());
                    }
                    let repr = tk.as_str_repr();
                    if seen_threads.insert(repr.clone()) {
                        review_threads.push(repr);
                    }
                }
            }
        }
        if let Some(raw_thread) = channel.get("thread").and_then(Value::as_str) {
            if let Ok(tk) = tofu_channels_router::channels::model::ThreadKey::parse(raw_thread) {
                let repr = tk.as_str_repr();
                if seen_threads.insert(repr.clone()) {
                    review_threads.push(repr);
                }
            }
        }
    }
    true
}

pub(super) fn resolve_channel_turn_context(cc: &CoordinationContext<'_>) -> ChannelTurnContext {
    let owner = cc.storage.owner_user_id;
    let Some(current_turn) = fetch_turn_with_projection(cc, cc.storage.turn_id) else {
        return ChannelTurnContext {
            authority: "nonhuman",
            review_event_ids: Vec::new(),
            review_threads: Vec::new(),
            owner_turn_id: None,
            owner_texts: Vec::new(),
        };
    };
    let parent_turn = current_turn
        .get("parentTurnId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|pid| fetch_turn_with_projection(cc, pid));

    let mut owner_turn_id: Option<String> = None;
    let mut owner_texts: Vec<String> = Vec::new();
    if is_genuine_owner_turn(&current_turn, owner) {
        owner_turn_id = current_turn
            .get("turnId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| Some(cc.storage.turn_id.to_owned()));
        if let Some(text) = extract_human_turn_text(&current_turn) {
            owner_texts.push(text);
        }
    } else if let Some(ref parent) = parent_turn {
        if is_genuine_owner_turn(parent, owner) {
            owner_turn_id = parent
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(text) = extract_human_turn_text(parent) {
                owner_texts.push(text);
            }
        }
    }
    for (_cmd_id, steer_text) in active_human_steers(&current_turn, owner) {
        owner_texts.push(steer_text);
        if owner_turn_id.is_none() {
            owner_turn_id = current_turn
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| Some(cc.storage.turn_id.to_owned()));
        }
    }

    let mut review_event_ids = Vec::new();
    let mut review_threads = Vec::new();
    let mut seen_events = HashSet::new();
    let mut seen_threads = HashSet::new();
    let mut has_third_party = false;

    for turn in [Some(&current_turn), parent_turn.as_ref()]
        .into_iter()
        .flatten()
    {
        if let Some(origin) = turn.pointer("/projection/origin") {
            has_third_party |= collect_channel_review_from_origin(
                origin,
                &mut review_event_ids,
                &mut review_threads,
                &mut seen_events,
                &mut seen_threads,
            );
        }
    }
    if let Some(injects) = current_turn
        .pointer("/projection/_userSteerInjects")
        .and_then(Value::as_array)
    {
        for rec in injects {
            if !matches!(
                rec.get("deliveryState").and_then(Value::as_str),
                Some("pending" | "delivered")
            ) {
                continue;
            }
            for ptr in ["/author/origin", "/author/projection/origin"] {
                if let Some(origin) = rec.pointer(ptr) {
                    has_third_party |= collect_channel_review_from_origin(
                        origin,
                        &mut review_event_ids,
                        &mut review_threads,
                        &mut seen_events,
                        &mut seen_threads,
                    );
                }
            }
        }
    }

    let authority = match (owner_turn_id.is_some(), has_third_party) {
        (true, true) => "merged",
        (true, false) => "owner",
        (false, true) => "third_party",
        (false, false) => "nonhuman",
    };
    ChannelTurnContext {
        authority,
        review_event_ids,
        review_threads,
        owner_turn_id,
        owner_texts,
    }
}

pub(super) fn list_owner_command_chat_threads(cc: &CoordinationContext<'_>) -> Vec<String> {
    let owner = cc.storage.owner_user_id;
    let prefix = format!("u{owner}/account/");
    let Ok(rows) = record_list_all(cc.storage.client, owner, CHANNELS_NAMESPACE, Some(&prefix))
    else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        if let Some(raw) = row.pointer("/value/commandChat").and_then(Value::as_str) {
            if let Ok(tk) = tofu_channels_router::channels::model::ThreadKey::parse(raw) {
                let repr = tk.as_str_repr();
                if seen.insert(repr.clone()) {
                    out.push(repr);
                }
            }
        }
    }
    out
}

pub(super) fn channel_thread_arg(args: &Value) -> Option<&str> {
    args.get("thread")
        .or_else(|| args.get("thread_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn trigger_channel_outbox_wake(cc: &CoordinationContext<'_>) {
    if let Some(wake) = cc.channel_outbox_wake {
        wake(cc.storage.owner_user_id);
    }
}

pub(in crate::engine::tools) fn tool_channel_threads(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let channel_filter = args
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;

    let account_prefix = match channel_filter {
        Some(ch) => format!("u{owner}/account/{ch}"),
        None => format!("u{owner}/account/"),
    };
    let thread_prefix = match channel_filter {
        Some(ch) => format!("u{owner}/thread/{ch}:"),
        None => format!("u{owner}/thread/"),
    };

    let account_rows = match record_list_all(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&account_prefix),
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel accounts: {err}"),
                is_error: true,
            }
        }
    };
    let thread_rows = match record_list(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&thread_prefix),
        limit,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel threads: {err}"),
                is_error: true,
            }
        }
    };

    let account_by_channel: HashMap<String, Value> = account_rows
        .iter()
        .filter_map(|row| {
            let key = row["key"].as_str()?;
            let ch = key.strip_prefix(&format!("u{owner}/account/"))?;
            Some((ch.to_owned(), row["value"].clone()))
        })
        .collect();
    let accounts: Vec<Value> = account_rows
        .into_iter()
        .filter_map(|row| {
            let key = row["key"].as_str()?;
            let channel = key.strip_prefix(&format!("u{owner}/account/"))?;
            let val = row.get("value")?;
            Some(json!({
                "channel": channel,
                "key": key,
                "enabled": val.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                "commandChat": val.get("commandChat").cloned().unwrap_or(Value::Null),
                "identity": val.get("identity").cloned().unwrap_or(Value::Null),
                "status": val.get("status").cloned().unwrap_or(Value::Null),
                "value": val,
            }))
        })
        .collect();
    let threads: Vec<Value> = thread_rows
        .into_iter()
        .filter_map(|row| {
            let key = row["key"].as_str()?;
            let canonical = key.strip_prefix(&format!("u{owner}/thread/"))?;
            let val = row.get("value")?;
            let (mode, reply_policy) =
                match tofu_channels_router::channels::model::ThreadKey::parse(canonical) {
                    Ok(tk) => {
                        let acc = account_by_channel.get(&tk.channel);
                        (
                            tofu_channels_router::channels::policy::effective_mode(
                                &tk,
                                Some(val),
                                acc,
                            ),
                            tofu_channels_router::channels::policy::effective_reply_policy_for(
                                &tk,
                                Some(val),
                                acc,
                            ),
                        )
                    }
                    Err(_) => (
                        val.get("mode")
                            .and_then(Value::as_str)
                            .unwrap_or("off")
                            .to_owned(),
                        tofu_channels_router::channels::policy::effective_reply_policy(Some(val)),
                    ),
                };
            Some(json!({
                "thread": canonical,
                "key": key,
                "title": val.get("title").and_then(Value::as_str).unwrap_or(""),
                "kind": val.get("kind").and_then(Value::as_str).unwrap_or(""),
                "mode": mode,
                "replyPolicy": reply_policy,
                "subscribers": val.get("subscribers").cloned().unwrap_or_else(|| json!([])),
                "lastEventAtMs": val.get("lastEventAtMs").cloned().unwrap_or(Value::Null),
                "value": val,
            }))
        })
        .collect();

    ToolRun::Finished {
        output: json!({
            "accounts": accounts,
            "count": threads.len(),
            "threads": threads,
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_channel_read(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let raw_thread = channel_thread_arg(args);
    let event_id = args
        .get("event_id")
        .or_else(|| args.get("eventId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 200) as usize;

    // Resolve thread prefix (canonical `u{owner}/event/{thread}/`).
    let thread_canonical = if let Some(t) = raw_thread {
        match tofu_channels_router::channels::model::ThreadKey::parse(t) {
            Ok(parsed) => Some(parsed.as_str_repr()),
            Err(err) => {
                return ToolRun::Finished {
                    output: json!({"error": err.code(), "detail": err.message}).to_string(),
                    is_error: true,
                };
            }
        }
    } else if let Some(eid) = event_id {
        tofu_channels_router::channels::model::parse_event_id(eid)
            .ok()
            .map(|(tk, _)| tk.as_str_repr())
    } else {
        None
    };

    let prefix = match &thread_canonical {
        Some(t) => format!("u{owner}/event/{t}/"),
        None => format!("u{owner}/event/"),
    };
    let turn_ctx = resolve_channel_turn_context(cc);
    if turn_ctx.authority == "third_party" {
        let mut review_args = Map::new();
        if let Some(ref t) = thread_canonical {
            review_args.insert("thread".into(), json!(t));
        }
        if let Some(eid) = event_id {
            review_args.insert("event_id".into(), json!(eid));
        }
        let cmd_chats = list_owner_command_chat_threads(cc);
        if let Err(err) = tofu_channels_router::channels::runtime::confine_review(
            "channel_read",
            &Value::Object(review_args),
            &turn_ctx.review_threads,
            &cmd_chats,
            None,
        ) {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    }
    let rows = match record_list(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&prefix),
        if event_id.is_some() { 200 } else { limit },
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel events: {err}"),
                is_error: true,
            }
        }
    };
    let mut events = Vec::new();
    for row in rows {
        let key = row["key"].as_str().unwrap_or("");
        let val = &row["value"];
        if !val.is_object() {
            continue;
        }
        if let Some(eid) = event_id {
            let matches_id = val["eventId"].as_str() == Some(eid)
                || val["id"].as_str() == Some(eid)
                || val["externalId"].as_str() == Some(eid)
                || key.ends_with(eid);
            if !matches_id {
                continue;
            }
        }
        events.push(val.clone());
        if events.len() >= limit {
            break;
        }
    }
    ToolRun::Finished {
        output: json!({
            "thread": thread_canonical,
            "count": events.len(),
            "events": events,
        })
        .to_string(),
        is_error: false,
    }
}
