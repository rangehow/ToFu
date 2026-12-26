use serde_json::{json, Value};

use crate::engine::tools::coordination_runtime::{
    now_unix_ms, record_delete, record_get, record_list_all, record_put, CoordinationContext,
};
use crate::engine::types::ToolRun;

use super::channel_threads::*;
use super::*;

pub(in crate::engine::tools) fn tool_channel_outbox(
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
    let turn_ctx = resolve_channel_turn_context(cc);
    let in_review = turn_ctx.authority == "third_party";
    if let Some(item_id) = args
        .get("item_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let outbox_key = format!("u{owner}/outbox/{item_id}");
        return match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &outbox_key) {
            Ok(row) if row.get("value").is_some_and(Value::is_object) => {
                let item = &row["value"];
                let thread = item["thread"].as_str().unwrap_or("");
                if in_review {
                    let cmd_chats = list_owner_command_chat_threads(cc);
                    if let Err(err) = tofu_channels_router::channels::runtime::confine_review(
                        "channel_outbox",
                        &json!({}),
                        &turn_ctx.review_threads,
                        &cmd_chats,
                        Some(thread),
                    ) {
                        return ToolRun::Finished {
                            output:
                                json!({"ok": false, "error": err.code(), "detail": err.message})
                                    .to_string(),
                            is_error: true,
                        };
                    }
                }
                let title = record_get(
                    cc.storage.client,
                    owner,
                    CHANNELS_NAMESPACE,
                    &format!("u{owner}/thread/{thread}"),
                )
                .ok()
                .and_then(|t| t["value"]["title"].as_str().map(str::to_owned))
                .unwrap_or_default();
                let view = tofu_channels_router::channels::model::outbox_item_view(item, &title)
                    .unwrap_or_else(|_| item.clone());
                ToolRun::Finished {
                    output: json!({"count": 1, "items": [view]}).to_string(),
                    is_error: false,
                }
            }
            Ok(_) => ToolRun::Finished {
                output: json!({"error": "outbox_item_not_found", "item_id": item_id}).to_string(),
                is_error: true,
            },
            Err(err) => ToolRun::Finished {
                output: format!("Error reading outbox item: {err}"),
                is_error: true,
            },
        };
    }

    let thread_filter = match channel_thread_arg(args) {
        Some(raw) => match tofu_channels_router::channels::model::ThreadKey::parse(raw) {
            Ok(k) => Some(k.as_str_repr()),
            Err(err) => {
                return ToolRun::Finished {
                    output: json!({"error": err.code(), "detail": err.message}).to_string(),
                    is_error: true,
                };
            }
        },
        None => None,
    };
    if in_review {
        let Some(ref t) = thread_filter else {
            return ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "outside_review",
                    "detail": "Unfiltered channel_outbox listings are not permitted during third-party channel review; specify a reviewed thread or item_id.",
                })
                .to_string(),
                is_error: true,
            };
        };
        let cmd_chats = list_owner_command_chat_threads(cc);
        if let Err(err) = tofu_channels_router::channels::runtime::confine_review(
            "channel_outbox",
            &json!({"thread": t}),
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
    let state_filter = args
        .get("state")
        .or_else(|| args.get("status"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100) as usize;

    let active_prefix = match &thread_filter {
        Some(t) => format!("u{owner}/outbox-active/{t}/"),
        None => format!("u{owner}/outbox-active/"),
    };
    let active_rows = match record_list_all(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&active_prefix),
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error listing channel outbox-active: {err}"),
                is_error: true,
            };
        }
    };

    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for row in active_rows {
        let Some(item_id) = row["value"]["itemId"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !seen.insert(item_id.to_owned()) {
            continue;
        }
        if let Ok(item_row) = record_get(
            cc.storage.client,
            owner,
            CHANNELS_NAMESPACE,
            &format!("u{owner}/outbox/{item_id}"),
        ) {
            if let Some(item) = item_row.get("value").filter(|v| v.is_object()) {
                if state_filter.is_some_and(|st| item["state"].as_str() != Some(st)) {
                    continue;
                }
                let view = tofu_channels_router::channels::model::outbox_item_view(item, "")
                    .unwrap_or_else(|_| item.clone());
                items.push(view);
                if items.len() >= limit {
                    break;
                }
            }
        }
    }

    // If the caller specifically asked for terminal states (e.g. `sent`, `discarded`),
    // also scan `u{owner}/outbox/` directly.
    if items.len() < limit
        && state_filter.is_some_and(|st| matches!(st, "sent" | "discarded" | "failed"))
    {
        if let Ok(all_rows) = record_list_all(
            cc.storage.client,
            owner,
            CHANNELS_NAMESPACE,
            Some(&format!("u{owner}/outbox/")),
        ) {
            for row in all_rows {
                let Some(item) = row.get("value").filter(|v| v.is_object()) else {
                    continue;
                };
                let id = item["id"].as_str().unwrap_or("");
                if id.is_empty() || !seen.insert(id.to_owned()) {
                    continue;
                }
                if thread_filter
                    .as_deref()
                    .is_some_and(|tf| item["thread"].as_str() != Some(tf))
                {
                    continue;
                }
                if state_filter.is_some_and(|st| item["state"].as_str() != Some(st)) {
                    continue;
                }
                let view = tofu_channels_router::channels::model::outbox_item_view(item, "")
                    .unwrap_or_else(|_| item.clone());
                items.push(view);
                if items.len() >= limit {
                    break;
                }
            }
        }
    }

    ToolRun::Finished {
        output: json!({"count": items.len(), "items": items}).to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_channel_outbox_approve(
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
    let Some(item_id) = args
        .get("item_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: channel_outbox_approve requires `item_id`".into(),
            is_error: true,
        };
    };
    let decision = args
        .get("decision")
        .or_else(|| args.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("approve")
        .trim();
    if !matches!(decision, "approve" | "discard" | "cancel") {
        return ToolRun::Finished {
            output: format!(
                "Error: invalid decision {decision:?}; expected `approve` or `discard`"
            ),
            is_error: true,
        };
    }

    // Block LLM self-approval / self-discard: require a genuine human owner Turn
    // (or active human steer) that explicitly names this draft's approval code.
    let turn_ctx = resolve_channel_turn_context(cc);
    let Some(owner_turn_id) = turn_ctx.owner_turn_id.as_deref() else {
        let code = tofu_channels_router::channels::model::approval_code(item_id);
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "approval_code_required",
                "detail": format!(
                    "Outbox decisions require a genuine human owner Turn naming approval code {code}; autonomous or synthetic turns may not decide drafts."
                ),
            })
            .to_string(),
            is_error: true,
        };
    };
    if let Err(err) = tofu_channels_router::channels::delivery::require_owner_named(
        &turn_ctx.owner_texts,
        item_id,
    ) {
        return ToolRun::Finished {
            output: json!({"ok": false, "error": err.code(), "detail": err.message}).to_string(),
            is_error: true,
        };
    }

    let outbox_key = format!("u{owner}/outbox/{item_id}");

    match decision {
        "approve" => {
            for attempt in 0..4u32 {
                let row =
                    match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &outbox_key) {
                        Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
                        Ok(_) => {
                            return ToolRun::Finished {
                                output:
                                    json!({"error": "outbox_item_not_found", "item_id": item_id})
                                        .to_string(),
                                is_error: true,
                            }
                        }
                        Err(err) => {
                            return ToolRun::Finished {
                                output: format!("Error reading outbox item: {err}"),
                                is_error: true,
                            }
                        }
                    };
                let item_version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
                let item = row["value"].clone();
                let current_state = item["state"].as_str().unwrap_or("");
                if matches!(current_state, "queued" | "sending" | "unknown" | "sent") {
                    if current_state == "queued" {
                        trigger_channel_outbox_wake(cc);
                    }
                    let view = tofu_channels_router::channels::model::outbox_item_view(&item, "")
                        .unwrap_or(item);
                    return ToolRun::Finished {
                        output: json!({"ok": true, "changed": false, "item": view}).to_string(),
                        is_error: false,
                    };
                }
                if current_state != "draft" {
                    return ToolRun::Finished {
                        output: json!({
                            "ok": false,
                            "error": "invalid_state",
                            "detail": format!("Only drafts can be approved (state {current_state})"),
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
                let thread_id = item["thread"].as_str().unwrap_or("");
                let key = match tofu_channels_router::channels::model::ThreadKey::parse(thread_id) {
                    Ok(k) => k,
                    Err(err) => {
                        return ToolRun::Finished {
                            output:
                                json!({"ok": false, "error": err.code(), "detail": err.message})
                                    .to_string(),
                            is_error: true,
                        };
                    }
                };
                let thread_storage_key = format!("u{owner}/thread/{thread_id}");
                let thread_row = match record_get(
                    cc.storage.client,
                    owner,
                    CHANNELS_NAMESPACE,
                    &thread_storage_key,
                ) {
                    Ok(r) => r,
                    Err(err) => {
                        return ToolRun::Finished {
                            output: format!("Error reading thread for approval: {err}"),
                            is_error: true,
                        };
                    }
                };
                let thread_version = thread_row
                    .get("version")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let mut thread_obj = thread_row
                    .get("value")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_else(|| default_channel_thread_doc(&key));
                let previous_seq = item["queueSeq"].as_u64().unwrap_or(0);
                let next_seq = thread_obj
                    .get("outboxSeq")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .max(previous_seq)
                    .saturating_add(1);
                thread_obj.insert("key".into(), json!(thread_id));
                thread_obj.insert("outboxSeq".into(), json!(next_seq));

                let now_ms = now_unix_ms();
                let transitioned = match tofu_channels_router::channels::outbox::transition_approve(
                    &item,
                    i64::try_from(now_ms).unwrap_or(0),
                    i64::try_from(next_seq).unwrap_or(0),
                    "owner_message",
                    owner_turn_id,
                ) {
                    Ok(Some(rec)) => Value::Object(rec),
                    Ok(None) => item.clone(),
                    Err(err) => {
                        return ToolRun::Finished {
                            output:
                                json!({"ok": false, "error": err.code(), "detail": err.message})
                                    .to_string(),
                            is_error: true,
                        };
                    }
                };
                let mut next_item = transitioned;
                next_item["updatedAtMs"] = json!(now_ms);

                // Atomic `channels_approval` commit (same transaction as `outbox_approval.rs`).
                let approval_payload = json!({
                    "namespace": CHANNELS_NAMESPACE,
                    "user_id": owner,
                    "channels_approval": {
                        "item_id": item_id,
                        "item_version": item_version,
                        "previous_queue_seq": previous_seq,
                        "item": next_item,
                        "thread_version": thread_version,
                        "thread": Value::Object(thread_obj),
                    },
                });
                let cmd_id = cc
                    .storage
                    .cmd_id(&format!("ch-outbox-approve:{item_id}:{attempt}"));
                match cc.storage.client.command(
                    "record.put",
                    approval_payload.as_object(),
                    Some(&cmd_id),
                    None,
                ) {
                    Ok(_) => {
                        trigger_channel_outbox_wake(cc);
                        let view =
                            tofu_channels_router::channels::model::outbox_item_view(&next_item, "")
                                .unwrap_or(next_item);
                        return ToolRun::Finished {
                            output: json!({"ok": true, "decision": "approve", "item": view})
                                .to_string(),
                            is_error: false,
                        };
                    }
                    Err(err) if err.code == "database_conflict" && attempt < 3 => continue,
                    Err(err) => {
                        return ToolRun::Finished {
                            output: format!(
                                "Error committing atomic channel outbox approval: {}",
                                err.diagnostic()
                            ),
                            is_error: true,
                        };
                    }
                }
            }
            ToolRun::Finished {
                output: "Error: channel outbox approval CAS conflict did not converge".into(),
                is_error: true,
            }
        }
        "discard" | "cancel" => {
            let row = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &outbox_key) {
                Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
                Ok(_) => {
                    return ToolRun::Finished {
                        output: json!({"error": "outbox_item_not_found", "item_id": item_id})
                            .to_string(),
                        is_error: true,
                    }
                }
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error reading outbox item: {err}"),
                        is_error: true,
                    }
                }
            };
            let item_version = row.get("version").and_then(Value::as_u64);
            let item = &row["value"];
            let now_ms = now_unix_ms();
            let transitioned = match tofu_channels_router::channels::outbox::transition_discard(
                item,
                i64::try_from(now_ms).unwrap_or(0),
                "owner_message",
                owner_turn_id,
            ) {
                Ok(v) => v,
                Err(err) => {
                    return ToolRun::Finished {
                        output: json!({"ok": false, "error": err.code(), "detail": err.message})
                            .to_string(),
                        is_error: true,
                    };
                }
            };
            let Some(mut next_rec) = transitioned else {
                let view = tofu_channels_router::channels::model::outbox_item_view(item, "")
                    .unwrap_or_else(|_| item.clone());
                return ToolRun::Finished {
                    output: json!({"ok": true, "changed": false, "item": view}).to_string(),
                    is_error: false,
                };
            };
            next_rec.insert("updatedAtMs".into(), json!(now_ms));
            let next_item = Value::Object(next_rec);
            if let Err(err) = record_put(
                cc.storage.client,
                owner,
                CHANNELS_NAMESPACE,
                &outbox_key,
                next_item.clone(),
                item_version,
                &cc.storage.cmd_id(&format!("ch-outbox-discard:{item_id}")),
            ) {
                return ToolRun::Finished {
                    output: format!("Error discarding outbox item: {err}"),
                    is_error: true,
                };
            }
            if let Some(thread_id) = item["thread"].as_str().filter(|s| !s.is_empty()) {
                let seq = item["queueSeq"].as_u64().unwrap_or(0);
                let active_key = format!("u{owner}/outbox-active/{thread_id}/{seq:020}-{item_id}");
                let _ = record_delete(
                    cc.storage.client,
                    owner,
                    CHANNELS_NAMESPACE,
                    &active_key,
                    None,
                    &cc.storage
                        .cmd_id(&format!("ch-outbox-discard-idx:{item_id}")),
                );
            }
            let view = tofu_channels_router::channels::model::outbox_item_view(&next_item, "")
                .unwrap_or(next_item);
            ToolRun::Finished {
                output: json!({"ok": true, "decision": "discard", "item": view}).to_string(),
                is_error: false,
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: invalid decision {other:?}; expected `approve` or `discard`"),
            is_error: true,
        },
    }
}

// ── Watchdog tools ───────────────────────────────────────────────────────────
