use serde_json::{json, Map, Value};

use crate::engine::tools::coordination_runtime::{
    binding_key, now_unix_ms, record_get, record_put, CoordinationContext,
    COORDINATION_BINDING_NAMESPACE,
};
use crate::engine::types::ToolRun;

use super::channel_threads::*;
use super::*;

/// Best-effort CAS update of the owner's unified IM progress/liveness watermark
/// (`u{owner}/reporting/progress_dedup`) whenever the Global Router or a Lead
/// sends a substantive message to the owner's command chat.
fn record_owner_im_watermark(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    now_ms: u64,
) {
    let key = tofu_channels_router::channels::reporting::progress_dedup_storage_key(owner);
    let now_i64 = i64::try_from(now_ms).unwrap_or(0);
    for attempt in 0..4u32 {
        let row = record_get(client, owner, CHANNELS_NAMESPACE, &key).ok();
        let ver = row
            .as_ref()
            .and_then(|r| r.get("version"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut dedup: tofu_channels_router::channels::reporting::ReportDeduplicator = row
            .as_ref()
            .and_then(|r| r.get("value"))
            .filter(|v| v.is_object())
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        dedup.record_owner_im_sent(
            tofu_channels_router::channels::reporting::OWNER_PROGRESS_TOPIC,
            now_i64,
        );
        let Ok(val) = serde_json::to_value(&dedup) else {
            return;
        };
        let cmd = format!("im-watermark:{owner}:{now_ms}:{attempt}");
        match record_put(
            client,
            owner,
            CHANNELS_NAMESPACE,
            &key,
            val,
            Some(ver),
            &cmd,
        ) {
            Ok(_) => return,
            Err(err) if err.contains("database_conflict") => continue,
            Err(_) => return,
        }
    }
}

pub(in crate::engine::tools) fn tool_channel_send(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let require_command_chat = match channel_role_gate(cc.role, true) {
        Ok(req) => req,
        Err(refused) => return refused,
    };
    let owner = cc.storage.owner_user_id;
    let Some(raw_thread) = channel_thread_arg(args) else {
        return ToolRun::Finished {
            output: "Error: channel_send requires `thread` (e.g. dx:gid:<digits> or github:<owner>/<repo>#<number>)".into(),
            is_error: true,
        };
    };
    let key = match tofu_channels_router::channels::model::ThreadKey::parse(raw_thread) {
        Ok(k) => k,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"error": err.code(), "detail": err.message}).to_string(),
                is_error: true,
            };
        }
    };
    let canonical = key.as_str_repr();
    let Some(text) = args
        .get("text")
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: channel_send requires non-empty `text`".into(),
            is_error: true,
        };
    };
    let idempotency_key = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("call:{}", cc.storage.call_id));
    let reply_to = args
        .get("reply_to")
        .or_else(|| args.get("reply_to_event_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let needs_approval = args
        .get("needs_approval")
        .or_else(|| args.get("require_approval"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attachments: Vec<Value> = args
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let turn_ctx = resolve_channel_turn_context(cc);
    let authority = turn_ctx.authority;
    let review = &turn_ctx.review_event_ids;

    if authority == "third_party" {
        let mut review_args = Map::new();
        review_args.insert("thread".into(), json!(canonical));
        if !attachments.is_empty() {
            review_args.insert("attachments".into(), Value::Array(attachments.clone()));
        } else if let Some(raw_att) = args.get("attachments") {
            if !raw_att.is_null() && !raw_att.is_array() {
                review_args.insert("attachments".into(), raw_att.clone());
            }
        }
        let cmd_chats = list_owner_command_chat_threads(cc);
        if let Err(err) = tofu_channels_router::channels::runtime::confine_review(
            "channel_send",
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

    // Load canonical account `u{owner}/account/{channel}` and thread `u{owner}/thread/{canonical}`.
    let account_key = format!("u{owner}/account/{}", key.channel);
    let account_row = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &account_key) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel account: {err}"),
                is_error: true,
            };
        }
    };
    let account_val = account_row
        .get("value")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(Value::Null);

    // L1 coordinators may send ONLY to the owner's command chat.
    if require_command_chat
        && !tofu_channels_router::channels::policy::is_command_chat(&canonical, Some(&account_val))
    {
        return ToolRun::RefusedBeforeEntry {
            reason: format!(
                "{:?} may only send to the owner's command chat; thread {canonical} is not the command chat",
                cc.role
            ),
        };
    }

    let thread_storage_key = format!("u{owner}/thread/{canonical}");
    let thread_row = match record_get(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &thread_storage_key,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel thread: {err}"),
                is_error: true,
            };
        }
    };
    let thread_version = thread_row
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let thread_val_opt = thread_row.get("value").filter(|v| v.is_object()).cloned();

    // Enforce C7/C11 admission policies via the single shared `tofu-channels-router` authority.
    let prepared = match tofu_channels_router::channels::outbox::prepare_enqueue(
        authority,
        &canonical,
        text,
        &idempotency_key,
        Some(&account_val),
        thread_val_opt.as_ref(),
        &attachments,
        reply_to,
        require_command_chat,
        review,
        needs_approval,
    ) {
        Ok(plan) => plan,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    };

    let command = prepared.command;
    let state = prepared.state.as_str();
    let decided_by = prepared.decided_by.as_str();
    let reply_external = prepared
        .reply_external
        .map(Value::String)
        .unwrap_or(Value::Null);

    // Owner command-chat publish gate (docs/CHANNELS.md C15/C16):
    // suppress empty/idle heartbeats and normalize internal IDs/paths/jargon
    // while leaving manual third-party drafts untouched.
    let gated_text_owned: String;
    let effective_text: &str = if command {
        if tofu_channels_router::channels::reporting::is_idle_heartbeat_or_noise(text) {
            return ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "suppressed": true,
                    "reason": "idle_heartbeat_suppressed",
                    "thread": canonical,
                })
                .to_string(),
                is_error: false,
            };
        }
        gated_text_owned = tofu_channels_router::channels::reporting::gate_owner_copy(text);
        if gated_text_owned.trim().is_empty()
            || tofu_channels_router::channels::reporting::is_idle_heartbeat_or_noise(
                &gated_text_owned,
            )
        {
            return ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "suppressed": true,
                    "reason": "idle_heartbeat_suppressed",
                    "thread": canonical,
                })
                .to_string(),
                is_error: false,
            };
        }
        gated_text_owned.as_str()
    } else {
        text
    };

    // Canonical 34-char `ob<32 hex>` id from the single `tofu-channels-router` authority
    // so idempotency retries and HTTP routes address the exact same `u{owner}/outbox/{item_id}`.
    let item_id = tofu_channels_router::channels::runtime::outbox_item_id(
        i64::try_from(owner).unwrap_or(0),
        &canonical,
        &idempotency_key,
    );
    let outbox_key = format!("u{owner}/outbox/{item_id}");

    // Idempotency replay / conflict check.
    if let Ok(existing_row) = record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &outbox_key)
    {
        if existing_row.get("value").is_some_and(Value::is_object) {
            let stored = &existing_row["value"];
            if let Err(err) = tofu_channels_router::channels::outbox::check_idempotency(
                stored,
                effective_text,
                reply_to,
                &attachments,
            ) {
                return ToolRun::Finished {
                    output: json!({"ok": false, "error": err.code(), "detail": err.message})
                        .to_string(),
                    is_error: true,
                };
            }
            let title = thread_val_opt
                .as_ref()
                .and_then(|t| t["title"].as_str())
                .unwrap_or("");
            let view = tofu_channels_router::channels::model::outbox_item_view(stored, title)
                .unwrap_or_else(|_| stored.clone());
            return ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "replayed": true,
                    "item_id": item_id,
                    "state": stored["state"],
                    "approval_code": if stored["state"] == "draft" {
                        json!(tofu_channels_router::channels::model::approval_code(&item_id))
                    } else {
                        Value::Null
                    },
                    "item": view,
                })
                .to_string(),
                is_error: false,
            };
        }
    }

    let now_ms = now_unix_ms();
    let mut thread_obj = thread_val_opt
        .as_ref()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| default_channel_thread_doc(&key));
    let queue_seq = if state == "queued" {
        let next_seq = thread_obj
            .get("outboxSeq")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(1);
        thread_obj.insert("outboxSeq".into(), json!(next_seq));
        next_seq
    } else {
        // Drafts reserve queueSeq=0 so atomic `channels_approval` can promote them
        // to `thread.outboxSeq + 1 > 0` and clean up `outbox-active/{thread}/0000...-{id}`.
        0
    };

    let origin = json!({
        "conversationId": cc.storage.conversation_id,
        "taskId": cc.storage.task_id,
        "turnId": turn_ctx.owner_turn_id.as_deref().unwrap_or(cc.storage.turn_id),
        "role": cc.role.as_str(),
    });
    let built = match tofu_channels_router::channels::outbox::build_enqueue_record(
        tofu_channels_router::channels::outbox::EnqueueRecordParams {
            item_id: &item_id,
            thread: &canonical,
            text: effective_text,
            idempotency_key: &idempotency_key,
            state,
            decided_by,
            command,
            origin,
            created_at_ms: i64::try_from(now_ms).unwrap_or(0),
            queue_seq: i64::try_from(queue_seq).unwrap_or(0),
            reply_to,
            reply_external,
            authority,
            attachments: attachments.clone(),
            account: Some(&account_val),
            required_binding: None,
        },
    ) {
        Ok(rec) => json!({ "record": Value::Object(rec) }),
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    };
    let record = built["record"].clone();

    // Persist thread `outboxSeq` (when advancing or creating thread doc).
    if state == "queued" || thread_version == 0 {
        if let Err(err) = record_put(
            cc.storage.client,
            owner,
            CHANNELS_NAMESPACE,
            &thread_storage_key,
            Value::Object(thread_obj.clone()),
            Some(thread_version),
            &cc.storage.cmd_id(&format!("ch-send-thread:{item_id}")),
        ) {
            return ToolRun::Finished {
                output: format!("Error updating channel thread outboxSeq: {err}"),
                is_error: true,
            };
        }
    }

    // Persist canonical outbox record `u{owner}/outbox/{item_id}`.
    if let Err(err) = record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &outbox_key,
        record.clone(),
        Some(0),
        &cc.storage.cmd_id(&format!("ch-send-outbox:{item_id}")),
    ) {
        return ToolRun::Finished {
            output: format!("Error writing canonical channel outbox record: {err}"),
            is_error: true,
        };
    }

    // Persist canonical active index `u{owner}/outbox-active/{thread}/{seq:020}-{item_id}`.
    let active_index_key = format!("u{owner}/outbox-active/{canonical}/{queue_seq:020}-{item_id}");
    if let Err(err) = record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &active_index_key,
        json!({"itemId": item_id}),
        Some(0),
        &cc.storage.cmd_id(&format!("ch-send-active:{item_id}")),
    ) {
        return ToolRun::Finished {
            output: format!("Error writing channel outbox-active index: {err}"),
            is_error: true,
        };
    }

    // Persist canonical audit index `u{owner}/audit/{channel}/{created_ms:013}-{item_id}` outside command chat.
    if !command {
        let audit_key = format!("u{owner}/audit/{}/{now_ms:013}-{item_id}", key.channel);
        let _ = record_put(
            cc.storage.client,
            owner,
            CHANNELS_NAMESPACE,
            &audit_key,
            json!({"itemId": item_id}),
            Some(0),
            &cc.storage.cmd_id(&format!("ch-send-audit:{item_id}")),
        );
    }

    if state == "queued" {
        if command {
            record_owner_im_watermark(cc.storage.client, owner, now_ms);
        }
        trigger_channel_outbox_wake(cc);
    }

    let title = thread_obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let view = tofu_channels_router::channels::model::outbox_item_view(&record, title)
        .unwrap_or_else(|_| record.clone());
    let approval_code = if state == "draft" {
        Some(tofu_channels_router::channels::model::approval_code(
            &item_id,
        ))
    } else {
        None
    };

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "item_id": item_id,
            "thread": canonical,
            "state": state,
            "approval_code": approval_code,
            "item": view,
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_channel_configure_thread(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let turn_ctx = resolve_channel_turn_context(cc);
    if turn_ctx.authority == "third_party" {
        if let Err(err) = tofu_channels_router::channels::runtime::confine_review(
            "channel_configure_thread",
            args,
            &turn_ctx.review_threads,
            &[],
            None,
        ) {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    }
    let owner = cc.storage.owner_user_id;
    let Some(raw_thread) = channel_thread_arg(args) else {
        return ToolRun::Finished {
            output: "Error: channel_configure_thread requires `thread`".into(),
            is_error: true,
        };
    };
    let has_mode = args.get("mode").is_some();
    let mode_arg = args.get("mode");
    let reply_policy_arg = args.get("reply_policy").or_else(|| args.get("replyPolicy"));
    let auto_rp_fallback = if reply_policy_arg.is_none() {
        args.get("auto_reply")
            .and_then(Value::as_bool)
            .map(|auto| json!(if auto { "auto" } else { "draft" }))
    } else {
        None
    };
    let effective_rp_arg = reply_policy_arg.or(auto_rp_fallback.as_ref());
    let has_rp = effective_rp_arg.is_some();
    let has_note = args.get("note").is_some();
    let note_arg = args.get("note");

    let (key, clean_note) = match tofu_channels_router::channels::runtime::validate_configure_thread(
        raw_thread,
        has_mode,
        mode_arg,
        has_rp,
        effective_rp_arg,
        has_note,
        note_arg,
    ) {
        Ok(validated) => validated,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    };
    let canonical = key.as_str_repr();
    let storage_key = format!("u{owner}/thread/{canonical}");

    let existing = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &storage_key) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel thread: {err}"),
                is_error: true,
            };
        }
    };
    let version = existing.get("version").and_then(Value::as_u64);
    let current_doc = Value::Object(
        existing
            .get("value")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| default_channel_thread_doc(&key)),
    );
    let account_opt = record_get(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &format!("u{owner}/account/{}", key.channel),
    )
    .ok()
    .and_then(|r| r.get("value").filter(|v| v.is_object()).cloned());

    let mut doc_val = tofu_channels_router::channels::runtime::apply_configure_thread(
        &key,
        &current_doc,
        account_opt.as_ref(),
        has_mode,
        mode_arg,
        has_rp,
        effective_rp_arg,
        has_note,
        clean_note.as_deref(),
        i64::try_from(now_unix_ms()).unwrap_or(0),
    );
    if let Some(doc) = doc_val.as_object_mut() {
        doc.insert("key".into(), json!(canonical));
        doc.insert("kind".into(), json!(key.kind));
        if let Some(title) = args.get("title").and_then(Value::as_str) {
            doc.insert("title".into(), json!(title));
        }
    }
    match record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &storage_key,
        doc_val.clone(),
        version,
        &cc.storage.cmd_id(&format!("ch-cfg:{canonical}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "thread": canonical,
                "mode": tofu_channels_router::channels::policy::effective_mode(
                    &key,
                    Some(&doc_val),
                    account_opt.as_ref(),
                ),
                "replyPolicy": tofu_channels_router::channels::policy::effective_reply_policy_for(
                    &key,
                    Some(&doc_val),
                    account_opt.as_ref(),
                ),
                "thread_record": doc_val,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error configuring channel thread: {err}"),
            is_error: true,
        },
    }
}

pub(in crate::engine::tools) fn tool_channel_subscription(
    cc: &CoordinationContext<'_>,
    args: &Value,
    subscribe: bool,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let turn_ctx = resolve_channel_turn_context(cc);
    if turn_ctx.authority == "third_party" {
        if let Err(err) = tofu_channels_router::channels::runtime::confine_review(
            if subscribe {
                "channel_subscribe"
            } else {
                "channel_unsubscribe"
            },
            args,
            &turn_ctx.review_threads,
            &[],
            None,
        ) {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    }
    let owner = cc.storage.owner_user_id;
    let Some(raw_thread) = channel_thread_arg(args) else {
        return ToolRun::Finished {
            output: "Error: `thread` is required".into(),
            is_error: true,
        };
    };
    let key = match tofu_channels_router::channels::model::ThreadKey::parse(raw_thread) {
        Ok(k) => k,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"error": err.code(), "detail": err.message}).to_string(),
                is_error: true,
            };
        }
    };
    let canonical = key.as_str_repr();
    let conversation_id = args
        .get("conversation_id")
        .or_else(|| args.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let proj = args.get("project_path").and_then(Value::as_str)?;
            record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(owner, proj),
            )
            .ok()
            .and_then(|r| r["value"]["conversationId"].as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| cc.storage.conversation_id.to_owned());

    let storage_key = format!("u{owner}/thread/{canonical}");
    let existing = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &storage_key) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel thread: {err}"),
                is_error: true,
            };
        }
    };
    let version = existing.get("version").and_then(Value::as_u64);
    let mut doc = existing
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| default_channel_thread_doc(&key));
    doc.insert("key".into(), json!(canonical));
    doc.insert("kind".into(), json!(key.kind));

    let mut subscribers: Vec<String> = doc
        .get("subscribers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if subscribe {
        if !subscribers.iter().any(|s| s == &conversation_id) {
            subscribers.push(conversation_id.clone());
        }
    } else {
        subscribers.retain(|s| s != &conversation_id);
    }
    doc.insert("subscribers".into(), json!(subscribers));

    match record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &storage_key,
        Value::Object(doc),
        version,
        &cc.storage
            .cmd_id(&format!("ch-sub:{subscribe}:{canonical}:{conversation_id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "thread": canonical,
                "conversation_id": conversation_id,
                "subscribed": subscribe,
                "subscribers": subscribers,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error updating channel thread subscribers: {err}"),
            is_error: true,
        },
    }
}
