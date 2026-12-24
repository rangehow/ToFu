use serde_json::{json, Map, Value};

use crate::engine::tools::coordination_runtime::{
    record_list, record_list_all, CoordinationContext,
};
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

use super::*;

pub(super) fn channel_role_gate(role: SessionRole, is_send: bool) -> Result<bool, ToolRun> {
    match role {
        SessionRole::GlobalRouterL0 | SessionRole::Unspecified => Ok(false),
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
        SessionRole::TaskWorkerL2 | SessionRole::Watchdog => Err(ToolRun::RefusedBeforeEntry {
            reason: format!("{:?} is not permitted to access external channels", role),
        }),
    }
}

pub(super) fn default_channel_thread_doc(
    key: &tofu_channels_router::channels::model::ThreadKey,
) -> Map<String, Value> {
    json!({
        "key": key.as_str_repr(),
        "kind": key.kind,
        "title": "",
        "mode": Value::Null,
        "replyPolicy": Value::Null,
        "subscribers": [],
        "watermark": Value::Null,
        "sinceMs": Value::Null,
        "lastEventAtMs": Value::Null,
        "outboxSeq": 0,
    })
    .as_object()
    .expect("default thread doc is object")
    .clone()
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

    let account_by_channel: std::collections::HashMap<String, Value> = account_rows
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
