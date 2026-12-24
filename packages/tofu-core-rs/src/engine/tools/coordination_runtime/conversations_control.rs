//! Conversation inspection, status, creation, and runtime control tools.

use super::*;

// ── Conversation inspection & control ────────────────────────────────────────

/// One conversation catalog row as this tool reports it. Storage wraps each
/// header in `metadata`, so identity, title and timestamps live there rather
/// than at the row's top level; a row without an id cannot be named by the
/// caller and is dropped.
pub(in crate::engine::tools) fn conversation_catalog_row(
    row: &Value,
    project_filter: Option<&str>,
    prefix: Option<&str>,
) -> Option<Value> {
    let meta = row.get("metadata").unwrap_or(row);
    let id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    if prefix.is_some_and(|prefix| !id.starts_with(prefix)) {
        return None;
    }
    let settings = meta.get("settings").or_else(|| row.get("settings"));
    let proj = settings
        .and_then(|settings| settings.get("projectPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if project_filter.is_some_and(|filter| normalize_project_path(proj) != filter) {
        return None;
    }
    Some(json!({
        "id": id,
        "title": meta.get("title").and_then(Value::as_str).unwrap_or(""),
        "project_path": proj,
        "updated_at": meta
            .get("updated_at")
            .and_then(Value::as_u64)
            .or_else(|| meta.get("updatedAt").and_then(Value::as_u64)),
        "rev": meta.get("rev").and_then(Value::as_u64),
    }))
}

/// The exclusive cursor after a catalog page's last row, or `None` when the
/// row cannot position the next page.
pub(in crate::engine::tools) fn catalog_page_cursor(items: &[Value]) -> Option<(u64, String)> {
    let last = items.last()?;
    let meta = last.get("metadata").unwrap_or(last);
    let updated_at_ms = meta.get("updated_at").and_then(Value::as_u64)?;
    let id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    Some((updated_at_ms, id.to_owned()))
}

pub(in crate::engine::tools) fn tool_list_conversations(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(40)
        .clamp(1, 100) as usize;
    let page_limit = limit.min(MAX_CONVERSATION_CATALOG_PAGE);
    let project_filter = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let prefix = args.get("prefix").and_then(Value::as_str);

    // Page through the byte-bounded catalog with bounded page size (`<= 50`)
    // so large conversation catalogs never hit `database_resource_exhausted`.
    let mut items = Vec::new();
    let mut cursor: Option<(u64, String)> = None;
    loop {
        let mut payload = json!({
            "user_id": cc.storage.owner_user_id,
            "catalog_page": true,
            "include_messages": false,
            "order_by": "updated_at_desc",
            "limit": page_limit,
            "settings_keys": ["projectPath"],
        });
        if let Some((before_updated_at, before_id)) = &cursor {
            payload["before_updated_at"] = json!(before_updated_at);
            payload["before_id"] = json!(before_id);
        }
        let raw =
            match cc
                .storage
                .client
                .query("conversation.list", payload.as_object(), None, None)
            {
                Ok(v) => v,
                Err(err) => return storage_err_run("list_conversations", err),
            };
        let (rows, has_more) = match &raw {
            Value::Object(page) => (
                page.get("items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                page.get("has_more")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            Value::Array(rows) => (rows.clone(), false),
            _ => (Vec::new(), false),
        };
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            if let Some(item) = conversation_catalog_row(row, project_filter.as_deref(), prefix) {
                items.push(item);
                if items.len() >= limit {
                    break;
                }
            }
        }
        if items.len() >= limit || !has_more {
            break;
        }
        let Some(next_cursor) = catalog_page_cursor(&rows) else {
            break;
        };
        if cursor.as_ref() == Some(&next_cursor) {
            break;
        }
        cursor = Some(next_cursor);
    }
    ToolRun::Finished {
        output: json!({"count": items.len(), "conversations": items}).to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_get_conversation(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .or_else(|| args.get("conv_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: get_conversation requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let tail = args
        .get("tail")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;
    let doc = match read_conversation_doc_window(
        cc.storage.client,
        cc.storage.owner_user_id,
        conv_id.trim(),
        tail,
    ) {
        Ok(d) if !d.is_null() => d,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({"error": "conversation_not_found", "conversation_id": conv_id})
                    .to_string(),
                is_error: true,
            };
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading conversation {conv_id}: {err}"),
                is_error: true,
            };
        }
    };
    let returned_messages = doc.get("messages").and_then(Value::as_array);
    let total_messages = doc
        .get("message_page")
        .and_then(|page| page.get("total_count").or_else(|| page.get("total")))
        .and_then(Value::as_u64)
        .or_else(|| doc.get("total_count").and_then(Value::as_u64))
        .or_else(|| doc.get("msg_count").and_then(Value::as_u64))
        .or_else(|| {
            doc.get("metadata")
                .and_then(|m| m.get("msg_count"))
                .and_then(Value::as_u64)
        })
        .unwrap_or_else(|| returned_messages.map_or(0, |arr| arr.len() as u64));
    let messages = returned_messages
        .map(|arr| {
            let start = arr.len().saturating_sub(tail);
            arr[start..]
                .iter()
                .map(|m| {
                    let content = m["content"].as_str().unwrap_or("");
                    let truncated: String = content.chars().take(2000).collect();
                    json!({
                        "role": m["role"],
                        "content": truncated,
                        "timestamp": m["timestamp"],
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    ToolRun::Finished {
        output: json!({
            "conversation_id": conv_id.trim(),
            "title": doc["title"].as_str().or_else(|| doc["metadata"]["title"].as_str()).unwrap_or(""),
            "rev": doc["rev"].as_u64().or_else(|| doc["metadata"]["rev"].as_u64()),
            "settings": doc.get("settings").or_else(|| doc["metadata"].get("settings")),
            "total_messages": total_messages,
            "messages": messages,
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_get_conversation_status(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .or_else(|| args.get("conv_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: get_conversation_status requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let conv_id = conv_id.trim();
    let doc =
        match read_conversation_doc(cc.storage.client, cc.storage.owner_user_id, conv_id, false) {
            Ok(d) if !d.is_null() => d,
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({"error": "conversation_not_found", "conversation_id": conv_id})
                        .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error inspecting conversation {conv_id}: {err}"),
                    is_error: true,
                };
            }
        };
    let active_jobs = match list_active_conversation_jobs(
        cc.storage.client,
        cc.storage.owner_user_id,
        Some(conv_id),
    ) {
        Ok(jobs) => jobs,
        Err(err) => {
            return ToolRun::Finished {
                output: format!(
                    "Error querying active worker jobs for conversation {conv_id}: {err}"
                ),
                is_error: true,
            };
        }
    };
    let active = !active_jobs.is_empty();
    ToolRun::Finished {
        output: json!({
            "conversation_id": conv_id,
            "title": doc["title"].as_str().or_else(|| doc["metadata"]["title"].as_str()).unwrap_or(""),
            "rev": doc["rev"].as_u64().or_else(|| doc["metadata"]["rev"].as_u64()),
            "running": active,
            "active_jobs": active_jobs,
            "settings": doc.get("settings").or_else(|| doc["metadata"].get("settings")),
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_create_conversation(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let conv_id = short_id(
        "conv",
        &format!(
            "{}:{}:{}",
            cc.storage.owner_user_id,
            cc.storage.call_id,
            now_unix_ms()
        ),
    );
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("New conversation");
    let project_path = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            resolve_conversation_model(
                cc.storage.client,
                cc.storage.owner_user_id,
                cc.storage.conversation_id,
                None,
                cc.data_root,
            )
        });
    let now_ms = now_unix_ms();
    let parent_folder_id = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    )
    .ok()
    .and_then(|doc| {
        doc.get("settings")
            .or_else(|| doc.pointer("/metadata/settings"))
            .and_then(|s| s.get("folderId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let mut settings = Map::new();
    if let Some(ref p) = project_path {
        settings.insert("projectPath".into(), json!(p));
    }
    if let Some(ref m) = model {
        settings.insert("model".into(), json!(m));
    }
    if !cc.storage.conversation_id.is_empty() {
        settings.insert(
            "parentConversationId".into(),
            json!(cc.storage.conversation_id),
        );
        if cc.role.is_coordination_role() {
            settings.insert(
                "_coordinatorSource".into(),
                json!(cc.storage.conversation_id),
            );
        }
    }
    if let Some(ref fid) = parent_folder_id {
        settings.insert("folderId".into(), json!(fid));
    }

    if let Some(initial) = args
        .get("initial_message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut cfg = settings.clone();
        if let Some(ref p) = project_path {
            cfg.insert("workspace".into(), json!(p));
        }
        let defaults = json!({
            "allowCreate": true,
            "title": title,
            "createdAt": now_ms,
            "settings": Value::Object(settings),
        });
        match enqueue_live_turn(
            cc.storage.client,
            cc.storage.owner_user_id,
            &conv_id,
            initial,
            "virtual_user",
            cfg,
            Some(defaults),
            None,
            true,
            false,
            &cc.storage.cmd_id(&format!("create-conv:{conv_id}")),
        ) {
            Ok(res) => ToolRun::Finished {
                output: json!({"ok": true, "conversation_id": conv_id, "dispatched": true, "turn": res["turn"]}).to_string(),
                is_error: false,
            },
            Err(err) => ToolRun::Finished {
                output: format!("Error creating conversation: {err}"),
                is_error: true,
            },
        }
    } else {
        let create_p = json!({
            "conv_id": conv_id,
            "user_id": cc.storage.owner_user_id,
            "title": title,
            "created_at": now_ms,
            "updated_at": now_ms,
            "settings": Value::Object(settings),
        });
        match cc.storage.client.command(
            "conversation.create",
            create_p.as_object(),
            Some(&cc.storage.cmd_id(&format!("create-conv:{conv_id}"))),
            None,
        ) {
            Ok(_) => ToolRun::Finished {
                output: json!({"ok": true, "conversation_id": conv_id, "title": title}).to_string(),
                is_error: false,
            },
            Err(err) => storage_err_run("create_conversation", err),
        }
    }
}

pub(in crate::engine::tools) fn tool_control_conversation(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: control_conversation requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let conv_id = conv_id.trim();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    match action {
        "status" => tool_get_conversation_status(cc, args),
        "answer" | "resume" => {
            crate::engine::tools::conversation_supervision::tool_conversation_intervene(cc, args)
        }
        "stop" | "abort" => {
            let raw_cause = args
                .get("cause")
                .and_then(Value::as_str)
                .or_else(|| args.get("reason").and_then(Value::as_str));
            let (reason_kind, note) = cancel_cause::control_cause_and_note(raw_cause);
            let actor = cc.actor("control_conversation");
            let record = CancelRecord::new(reason_kind, actor.clone(), note.clone());
            let reason = record.encode();
            let trace = cancel_cause::TurnControlRecord::new(
                cc.storage.owner_user_id,
                action,
                conv_id,
                actor,
                reason_kind,
                note,
            );
            eprintln!("tofu-engine serve: {}", trace.log_line());
            match cancel_conversation_execution(
                cc.storage.client,
                cc.storage.owner_user_id,
                conv_id,
                cc.registry,
                &reason,
                &cc.storage.cmd_id(&format!("ctrl-stop:{conv_id}")),
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({"ok": true, "action": action, "cancel_cause": reason_kind, "result": res}).to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error stopping conversation {conv_id}: {err}"),
                    is_error: true,
                },
            }
        }
        "steer" | "follow_up" => {
            let Some(instruction) = args
                .get("instruction")
                .or_else(|| args.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: format!(
                        "Error: control_conversation(action={action:?}) requires `instruction`"
                    ),
                    is_error: true,
                };
            };
            let model = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    resolve_conversation_model(
                        cc.storage.client,
                        cc.storage.owner_user_id,
                        conv_id,
                        Some(cc.storage.conversation_id),
                        cc.data_root,
                    )
                })
                .unwrap_or_else(|| "default".to_owned());
            let mut cfg = Map::new();
            cfg.insert("model".into(), json!(model));
            if let Ok(doc) =
                read_conversation_doc(cc.storage.client, cc.storage.owner_user_id, conv_id, false)
            {
                if let Some(settings) = doc
                    .get("settings")
                    .or_else(|| doc["metadata"].get("settings"))
                    .and_then(Value::as_object)
                {
                    if let Some(proj) = settings
                        .get("projectPath")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        cfg.insert("projectPath".into(), json!(proj));
                        cfg.insert("workspace".into(), json!(proj));
                    }
                    if let Some(role) = settings
                        .get("sessionRole")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        cfg.insert("sessionRole".into(), json!(role));
                    } else if settings.get("_globalRouter") == Some(&Value::Bool(true)) {
                        cfg.insert("sessionRole".into(), json!("global_router_l0"));
                    } else if settings.get("_routerWatchdog") == Some(&Value::Bool(true)) {
                        cfg.insert("sessionRole".into(), json!("watchdog"));
                    } else if settings
                        .get("_coordinatorProvision")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                    {
                        cfg.insert("sessionRole".into(), json!("project_coordinator_l1"));
                    } else if let Some(proj) = settings
                        .get("projectPath")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let norm = normalize_project_path(proj);
                        if cc.data_root.is_some_and(|root| {
                            norm == router_home_path(root, cc.storage.owner_user_id)
                        }) {
                            cfg.insert("sessionRole".into(), json!("global_router_l0"));
                        } else if cc.data_root.is_some_and(|root| {
                            norm == watchdog_home_path(root, cc.storage.owner_user_id)
                        }) {
                            cfg.insert("sessionRole".into(), json!("watchdog"));
                        } else if let Ok(binding_row) = record_get(
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            COORDINATION_BINDING_NAMESPACE,
                            &binding_key(cc.storage.owner_user_id, &norm),
                        ) {
                            let val = &binding_row["value"];
                            let avail = val
                                .get("availability")
                                .and_then(Value::as_str)
                                .unwrap_or("available");
                            if avail == "available"
                                && val["conversationId"].as_str() == Some(conv_id)
                            {
                                cfg.insert("sessionRole".into(), json!("project_coordinator_l1"));
                                if let Some(rev) =
                                    binding_row.get("version").and_then(Value::as_u64)
                                {
                                    cfg.insert("coordinatorBindingRevision".into(), json!(rev));
                                }
                            }
                        }
                    }
                }
            }
            let cmd = args
                .get("idempotency_key")
                .and_then(Value::as_str)
                .map(|k| format!("ctrl-follow:{conv_id}:{k}"))
                .unwrap_or_else(|| cc.storage.cmd_id(&format!("ctrl-follow:{conv_id}")));
            match enqueue_or_steer_live_turn(
                cc.storage.client,
                cc.storage.owner_user_id,
                conv_id,
                instruction,
                "virtual_user",
                cfg,
                None,
                None,
                false,
                action == "steer",
                "peer_msg",
                &cmd,
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": action,
                        "conversation_id": conv_id,
                        "delivery": res["delivery"],
                        "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                        "queue_id": res["queue_id"],
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error sending {action} to {conv_id}: {err}"),
                    is_error: true,
                },
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: unsupported control_conversation action {other:?}"),
            is_error: true,
        },
    }
}

// ── Canonical Project Mailbox (`project.conversation_messages.v1`) ────────────
