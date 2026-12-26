//! Canonical project mailbox (`project.conversation_messages.v1`) send/read/consider tools.

use super::*;

pub(in crate::engine::tools) struct StorageV2MailboxStore<'a> {
    pub(in crate::engine::tools) client: &'a StorageV2Client,
    pub(in crate::engine::tools) owner: u64,
}

#[derive(Debug)]
pub(in crate::engine::tools) struct MailboxStoreError {
    pub(in crate::engine::tools) code: String,
    pub(in crate::engine::tools) detail: String,
    pub(in crate::engine::tools) retryable: bool,
}

impl MailboxStoreError {
    pub(in crate::engine::tools) fn diagnostic(&self) -> String {
        format!("{}: {}", self.code, self.detail)
    }
}

impl tofu_turn_lifecycle::project_mailbox_write::MailboxStore for StorageV2MailboxStore<'_> {
    type Error = MailboxStoreError;

    fn get(&self, namespace: &str, key: &str) -> Result<Value, Self::Error> {
        let payload = json!({
            "namespace": namespace,
            "key": key,
            "user_id": self.owner,
        });
        self.client
            .query("record.get", payload.as_object(), None, None)
            .map_err(|e| MailboxStoreError {
                code: e.code.clone(),
                detail: e.diagnostic(),
                retryable: e.code.contains("timeout") || e.code.contains("unavailable"),
            })
    }

    fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        command: Option<&str>,
    ) -> Result<Option<Value>, Self::Error> {
        let mut payload = json!({
            "namespace": namespace,
            "key": key,
            "user_id": self.owner,
            "value": value,
        });
        if let Some(ver) = expected {
            payload["expected_version"] = json!(ver);
        }
        match self
            .client
            .command("record.put", payload.as_object(), command, None)
        {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.code == "database_conflict" => Ok(None),
            Err(e) => Err(MailboxStoreError {
                code: e.code.clone(),
                detail: e.diagnostic(),
                retryable: e.code.contains("timeout") || e.code.contains("unavailable"),
            }),
        }
    }

    fn retryable(error: &Self::Error) -> bool {
        error.retryable
    }

    fn error(&self, code: &str, detail: &str) -> Self::Error {
        MailboxStoreError {
            code: code.to_owned(),
            detail: detail.to_owned(),
            retryable: false,
        }
    }
}

pub(in crate::engine::tools) fn mailbox_binding_value(
    owner: u64,
    project_path: &str,
    recipient_conv_id: &str,
) -> Value {
    json!({
        "owner": owner as i64,
        "project": project_path,
        "recipient": recipient_conv_id,
    })
}

pub(in crate::engine::tools) fn default_mailbox_head(binding: &Value) -> Value {
    json!({
        "binding": binding,
        "sealed": 0,
        "open": [],
        "ticketBase": 0,
        "tickets": 0,
        "voided": [],
        "stalled": Value::Null,
    })
}

fn same_message_id_sequence(a: &[Value], b: &[Value]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(lhs, rhs)| {
        let lid = lhs.get("id").and_then(Value::as_str).unwrap_or("");
        let rid = rhs.get("id").and_then(Value::as_str).unwrap_or("");
        !lid.is_empty() && lid == rid
    })
}

fn mark_message_input_confirmed(msg: &mut Value) -> bool {
    if msg.get("state").and_then(Value::as_str) != Some("submitted") {
        return false;
    }
    let rev = msg.get("revision").and_then(Value::as_i64).unwrap_or(1);
    if let Some(obj) = msg.as_object_mut() {
        obj.insert("state".into(), json!("input_confirmed"));
        obj.insert("decision".into(), json!("accepted"));
        obj.insert("decisionAuto".into(), json!(true));
        obj.insert("deliveredRevision".into(), json!(rev));
        obj.insert("revision".into(), json!(rev + 1));
        return true;
    }
    false
}

/// Absorb any unabsorbed arrival tickets (`{mailbox}:arrival:{t}`) into the
/// mailbox head's `open` segment (sealing when `messagesPerSegment` is reached)
/// so readers, `consider_project_message`, and `drain_pending_project_mailbox`
/// operate on one consistent canonical history.
pub(in crate::engine::tools) fn absorb_mailbox_arrivals(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    recipient_conv_id: &str,
) -> Result<(String, Value, u64), String> {
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();
    let per_segment = tofu_turn_lifecycle::project_mailbox_write::limit("messagesPerSegment");
    let cas_attempts = tofu_turn_lifecycle::project_mailbox_write::limit("casAttempts").max(2);
    let norm_project = normalize_project_path(project_path);
    let mailbox = tofu_turn_lifecycle::project_domain::mailbox_binding_key(
        owner as i64,
        &norm_project,
        recipient_conv_id,
    );
    let binding = mailbox_binding_value(owner, &norm_project, recipient_conv_id);

    for attempt in 0..cas_attempts {
        let head_row = record_get(client, owner, ns, &mailbox)?;
        let head_ver = head_row.get("version").and_then(Value::as_u64).unwrap_or(0);
        let mut head = if head_row.get("value").is_some_and(Value::is_object) {
            head_row["value"].clone()
        } else {
            default_mailbox_head(&binding)
        };
        let tickets_row = record_get(client, owner, ns, &format!("{mailbox}:tickets"))?;
        let max_ticket = tickets_row
            .get("version")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let absorbed = head.get("tickets").and_then(Value::as_u64).unwrap_or(0);
        if max_ticket <= absorbed {
            return Ok((mailbox, head, head_ver));
        }

        let mut open = head
            .get("open")
            .or_else(|| head.get("messages"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut sealed = head.get("sealed").and_then(Value::as_u64).unwrap_or(0);
        let mut voided: Vec<u64> = head
            .get("voided")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        let mut seen_ids: std::collections::HashSet<String> = open
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let mut next_tickets = absorbed;
        let mut changed = false;
        let mut retry_from_head = false;

        for ticket in (absorbed + 1)..=max_ticket {
            let arrival_row =
                record_get(client, owner, ns, &format!("{mailbox}:arrival:{ticket}"))?;
            if arrival_row.is_null() || !arrival_row.get("value").is_some_and(Value::is_object) {
                // Arrival not yet materialized; stop advancing past gap.
                break;
            }
            let val = &arrival_row["value"];
            if val.get("void").and_then(Value::as_bool) == Some(true) {
                if !voided.contains(&ticket) {
                    voided.push(ticket);
                }
                next_tickets = ticket;
                changed = true;
                continue;
            }
            let msg_id = val.get("id").and_then(Value::as_str).unwrap_or("");
            if !msg_id.is_empty() && !seen_ids.contains(msg_id) {
                if open.len() >= per_segment {
                    let seg_key = format!("{mailbox}:segment:{sealed}");
                    let seg_doc = json!({
                        "binding": binding,
                        "segment": sealed,
                        "messages": open,
                    });
                    match record_put(
                        client,
                        owner,
                        ns,
                        &seg_key,
                        seg_doc,
                        Some(0),
                        &format!("mbox-seal:{mailbox}:{sealed}"),
                    ) {
                        Ok(_) => {}
                        Err(err) if err.contains("database_conflict") => {
                            // Segment seal is idempotent: if a previous attempt
                            // already wrote this exact segment (e.g., before its
                            // `head` CAS conflicted), accept it and finish
                            // advancing `head`; if another writer sealed a
                            // different batch, reload `head` cleanly.
                            let existing_same = record_get(client, owner, ns, &seg_key)
                                .ok()
                                .and_then(|r| {
                                    r.get("value")
                                        .and_then(|v| v.get("messages"))
                                        .and_then(Value::as_array)
                                        .cloned()
                                })
                                .is_some_and(|existing_msgs| {
                                    same_message_id_sequence(&existing_msgs, &open)
                                });
                            if !existing_same {
                                if attempt + 1 < cas_attempts {
                                    retry_from_head = true;
                                    break;
                                }
                                return Err(format!(
                                    "mailbox segment seal persistence failed mailbox={mailbox} segment={sealed}: {err}"
                                ));
                            }
                        }
                        Err(err) => {
                            return Err(format!(
                                "mailbox segment seal persistence failed mailbox={mailbox} segment={sealed}: {err}"
                            ));
                        }
                    }
                    open = Vec::new();
                    seen_ids.clear();
                    sealed += 1;
                }
                open.push(val.clone());
                seen_ids.insert(msg_id.to_owned());
                let loc_key = format!("{mailbox}:message:{msg_id}");
                if let Ok(loc_row) = record_get(client, owner, ns, &loc_key) {
                    let loc_ver = loc_row.get("version").and_then(Value::as_u64);
                    record_put(
                        client,
                        owner,
                        ns,
                        &loc_key,
                        json!({"segment": sealed}),
                        loc_ver,
                        &format!("mbox-loc:{mailbox}:{msg_id}:{sealed}"),
                    )
                    .map_err(|err| {
                        format!(
                            "mailbox message location persistence failed mailbox={mailbox} message={msg_id}: {err}"
                        )
                    })?;
                }
            }
            next_tickets = ticket;
            changed = true;
        }

        if retry_from_head {
            continue;
        }

        if !changed {
            return Ok((mailbox, head, head_ver));
        }

        head["binding"] = binding.clone();
        head["sealed"] = json!(sealed);
        head["open"] = Value::Array(open);
        head["tickets"] = json!(next_tickets);
        head["voided"] = json!(voided);
        head["stalled"] = Value::Null;
        if let Some(obj) = head.as_object_mut() {
            obj.remove("messages");
        }

        let cmd = format!(
            "mbox-absorb:{mailbox}:{next_tickets}:{attempt}:{}",
            now_unix_ms()
        );
        match record_put(
            client,
            owner,
            ns,
            &mailbox,
            head.clone(),
            Some(head_ver),
            &cmd,
        ) {
            Ok(receipt) => {
                let new_ver = receipt
                    .get("version")
                    .and_then(Value::as_u64)
                    .unwrap_or(head_ver + 1);
                return Ok((mailbox, head, new_ver));
            }
            Err(err) if err.contains("database_conflict") && attempt + 1 < cas_attempts => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err("mailbox arrival absorption CAS did not converge".to_owned())
}

pub(in crate::engine::tools) fn resolve_lead_binding_for_conversation(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
) -> Option<(String, Value)> {
    let rows = record_list_all(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .ok()?;
    for row in rows {
        let val = &row["value"];
        if val.get("conversationId").and_then(Value::as_str) == Some(conv_id) {
            if let Some(proj) = val.get("projectPath").and_then(Value::as_str) {
                return Some((normalize_project_path(proj), val.clone()));
            }
        }
    }
    None
}

pub(in crate::engine::tools) fn load_all_mailbox_messages(
    client: &StorageV2Client,
    owner: u64,
    mailbox: &str,
    head: &Value,
) -> Vec<Value> {
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();
    let sealed = head.get("sealed").and_then(Value::as_u64).unwrap_or(0);
    let mut all = Vec::new();
    for seg in 0..sealed {
        if let Ok(seg_row) = record_get(client, owner, ns, &format!("{mailbox}:segment:{seg}")) {
            if let Some(arr) = seg_row["value"]["messages"].as_array() {
                all.extend(arr.iter().cloned());
            }
        }
    }
    if let Some(open) = head
        .get("open")
        .or_else(|| head.get("messages"))
        .and_then(Value::as_array)
    {
        all.extend(open.iter().cloned());
    }
    all
}

/// Append a non-waking canonical `project.conversation_messages.v1` reference
/// note to `recipient_conv_id`'s mailbox (Layer 4 context on its next Turn).
/// Idempotent on `idempotency_key`; best-effort and never starts a Turn.
pub(crate) fn record_non_waking_mailbox_note(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    recipient_conv_id: &str,
    sender_id: &str,
    idempotency_key: &str,
    content: &str,
) -> Result<(), String> {
    let norm_project = normalize_project_path(project_path);
    if norm_project.is_empty() || recipient_conv_id.trim().is_empty() || content.trim().is_empty() {
        return Ok(());
    }
    let mailbox = tofu_turn_lifecycle::project_domain::mailbox_binding_key(
        owner as i64,
        &norm_project,
        recipient_conv_id,
    );
    let binding = mailbox_binding_value(owner, &norm_project, recipient_conv_id);
    let max_chars = tofu_turn_lifecycle::project_mailbox_write::limit("messageChars");
    let max_bytes = tofu_turn_lifecycle::project_mailbox_write::limit("messageBytes");
    let submit_args = json!({
        "content": content,
        "idempotency_key": idempotency_key,
        "kind": "reference",
    });
    let prepared = tofu_turn_lifecycle::project_domain::prepare_submit_message(
        &mailbox,
        sender_id,
        &submit_args,
        idempotency_key,
        "",
        now_unix_ms() as i64,
        max_chars,
        max_bytes,
    )
    .map_err(|err| err.message)?;
    let store = StorageV2MailboxStore { client, owner };
    tofu_turn_lifecycle::project_mailbox_write::append(&store, &mailbox, &binding, &prepared)
        .map(|_| ())
        .map_err(|err| err.diagnostic())
}

/// Drain unread (`state == "submitted"`) project mailbox messages for a
/// Coordinator/Router conversation across both sealed segments (tracked by
/// `head.drainedSealed` watermark so burst arrivals sealed into segments are
/// never lost) and the open segment, marking them `input_confirmed` and
/// auto-accepted on delivery per `contracts/project_messages_v1.json`, and
/// returning rendered `<project-message ...>` blocks ready for prompt injection.
pub fn drain_pending_project_mailbox(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    recipient_conv_id: &str,
) -> Vec<String> {
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();
    let batch_size = tofu_turn_lifecycle::project_mailbox_write::limit("batchSize");
    let cas_attempts = tofu_turn_lifecycle::project_mailbox_write::limit("casAttempts").max(2);
    let norm_project = normalize_project_path(project_path);

    let Ok((mailbox, initial_head, initial_head_ver)) =
        absorb_mailbox_arrivals(client, owner, &norm_project, recipient_conv_id)
    else {
        return Vec::new();
    };
    let sealed = initial_head
        .get("sealed")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let initial_drained_sealed = initial_head
        .get("drainedSealed")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(sealed);

    let mut committed_delivered: Vec<Value> = Vec::new();
    let mut new_drained_sealed = initial_drained_sealed;

    // 1. Drain unread `"submitted"` messages from sealed segments starting at
    //    `drainedSealed`, advancing the watermark monotonically once a segment
    //    has zero remaining `"submitted"` messages.
    for seg_idx in initial_drained_sealed..sealed {
        if committed_delivered.len() >= batch_size {
            break;
        }
        let seg_key = format!("{mailbox}:segment:{seg_idx}");
        for seg_attempt in 0..cas_attempts {
            let Ok(seg_row) = record_get(client, owner, ns, &seg_key) else {
                break;
            };
            if seg_row.is_null() || !seg_row.get("value").is_some_and(Value::is_object) {
                if seg_idx == new_drained_sealed {
                    new_drained_sealed = seg_idx + 1;
                }
                break;
            }
            let seg_ver = seg_row.get("version").and_then(Value::as_u64);
            let mut seg_doc = seg_row["value"].clone();
            let Some(msgs) = seg_doc.get_mut("messages").and_then(Value::as_array_mut) else {
                if seg_idx == new_drained_sealed {
                    new_drained_sealed = seg_idx + 1;
                }
                break;
            };
            let remaining_cap = batch_size.saturating_sub(committed_delivered.len());
            let mut seg_delivered = Vec::new();
            for msg in msgs.iter_mut() {
                if seg_delivered.len() >= remaining_cap {
                    break;
                }
                if mark_message_input_confirmed(msg) {
                    seg_delivered.push(msg.clone());
                }
            }
            let any_remaining = msgs
                .iter()
                .any(|m| m.get("state").and_then(Value::as_str) == Some("submitted"));
            if seg_delivered.is_empty() {
                if !any_remaining && seg_idx == new_drained_sealed {
                    new_drained_sealed = seg_idx + 1;
                }
                break;
            }
            let cmd = format!(
                "mbox-drain-seg:{mailbox}:{seg_idx}:v{}:{seg_attempt}",
                seg_ver.unwrap_or(0)
            );
            match record_put(client, owner, ns, &seg_key, seg_doc, seg_ver, &cmd) {
                Ok(_) => {
                    committed_delivered.extend(seg_delivered);
                    if !any_remaining && seg_idx == new_drained_sealed {
                        new_drained_sealed = seg_idx + 1;
                    }
                    break;
                }
                Err(err) if err.contains("database_conflict") && seg_attempt + 1 < cas_attempts => {
                    continue;
                }
                Err(_) => break,
            }
        }
    }

    // 2. Drain remaining batch capacity from `head.open` and persist the
    //    updated `drainedSealed` watermark.
    let need_open_or_watermark =
        committed_delivered.len() < batch_size || new_drained_sealed > initial_drained_sealed;
    if need_open_or_watermark {
        let mut head_opt = Some((initial_head, initial_head_ver));
        for attempt in 0..cas_attempts {
            let (mut head, head_ver) = match head_opt.take() {
                Some(pair) if attempt == 0 => pair,
                _ => match record_get(client, owner, ns, &mailbox) {
                    Ok(row) if row.get("value").is_some_and(Value::is_object) => (
                        row["value"].clone(),
                        row.get("version").and_then(Value::as_u64).unwrap_or(0),
                    ),
                    _ => break,
                },
            };
            let prev_watermark = head
                .get("drainedSealed")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let target_watermark = prev_watermark.max(new_drained_sealed);
            let watermark_changed = target_watermark > prev_watermark;
            if watermark_changed {
                head["drainedSealed"] = json!(target_watermark);
            }
            let remaining_cap = batch_size.saturating_sub(committed_delivered.len());
            let mut open_delivered = Vec::new();
            if remaining_cap > 0 {
                if let Some(open) = head.get_mut("open").and_then(Value::as_array_mut) {
                    for msg in open.iter_mut() {
                        if open_delivered.len() >= remaining_cap {
                            break;
                        }
                        if mark_message_input_confirmed(msg) {
                            open_delivered.push(msg.clone());
                        }
                    }
                }
            }
            if open_delivered.is_empty() && !watermark_changed {
                break;
            }
            let cmd = format!("mbox-drain:{mailbox}:v{head_ver}:{attempt}");
            match record_put(client, owner, ns, &mailbox, head, Some(head_ver), &cmd) {
                Ok(_) => {
                    committed_delivered.extend(open_delivered);
                    break;
                }
                Err(err) if err.contains("database_conflict") && attempt + 1 < cas_attempts => {
                    continue;
                }
                Err(_) => break,
            }
        }
    }

    committed_delivered
        .iter()
        .map(|msg| {
            tofu_turn_lifecycle::project_domain::render_project_message_block(
                msg,
                CROSS_PROJECT_MAILBOX_LABEL,
                None,
            )
        })
        .collect()
}

pub(in crate::engine::tools) fn tool_send_project_message(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(content) = args
        .get("content")
        .or_else(|| args.get("body"))
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: send_project_message requires non-empty `content`".into(),
            is_error: true,
        };
    };

    let sender_project = effective_project_path(cc, &json!({}));
    let explicit_target_project = args
        .get("target_project_path")
        .or_else(|| args.get("project_path"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let explicit_target_conv = args
        .get("conversation_id")
        .or_else(|| args.get("target_conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    // Resolve recipient conversation + recipient project path.
    let (recipient_conv_id, recipient_project, recipient_is_lead) = match (
        explicit_target_conv,
        explicit_target_project,
    ) {
        (Some(conv_id), proj_opt) => {
            if let Some((bound_proj, _)) = resolve_lead_binding_for_conversation(
                cc.storage.client,
                cc.storage.owner_user_id,
                &conv_id,
            ) {
                (conv_id, proj_opt.unwrap_or(bound_proj), true)
            } else {
                let doc_proj = read_conversation_doc(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &conv_id,
                    false,
                )
                .ok()
                .and_then(|d| {
                    d.get("settings")
                        .or_else(|| d.get("metadata").and_then(|m| m.get("settings")))
                        .and_then(|s| s.get("projectPath"))
                        .and_then(Value::as_str)
                        .map(normalize_project_path)
                        .filter(|s| !s.is_empty())
                });
                let proj = proj_opt
                    .or(doc_proj)
                    .unwrap_or_else(|| sender_project.clone());
                (conv_id, proj, false)
            }
        }
        (None, Some(proj)) => {
            let key = binding_key(cc.storage.owner_user_id, &proj);
            let conv = record_get(
                cc.storage.client,
                cc.storage.owner_user_id,
                COORDINATION_BINDING_NAMESPACE,
                &key,
            )
            .ok()
            .and_then(|r| {
                r["value"]["conversationId"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            });
            let Some(conv_id) = conv else {
                return ToolRun::Finished {
                    output: json!({
                        "error": "recipient_not_found",
                        "detail": format!("No bound lead conversation found for project {proj}; provide `conversation_id`."),
                    })
                    .to_string(),
                    is_error: true,
                };
            };
            (conv_id, proj, true)
        }
        (None, None) => {
            return ToolRun::Finished {
                output: "Error: send_project_message requires `conversation_id` (or `target_project_path`)"
                    .into(),
                is_error: true,
            };
        }
    };

    // Cross-project lead rule (`contracts/project_messages_v1.json`):
    // Only the owner's LIVE current project leads (Global Router and Project
    // Routers) message each other across projects; a lead never addresses
    // another project's Worker, and a rebound sender sends nothing new across
    // projects.
    let cross_project = !sender_project.is_empty() && sender_project != recipient_project;
    if cross_project {
        let sender_is_lead = matches!(
            cc.role,
            SessionRole::GlobalRouterL0
                | SessionRole::AttendedCoordinator
                | SessionRole::ProjectCoordinatorL1
        );
        if !sender_is_lead {
            return ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "{:?} cannot send cross-project messages; relay through your Project Coordinator lead",
                    cc.role
                ),
            };
        }
        let sender_live_binding = resolve_lead_binding_for_conversation(
            cc.storage.client,
            cc.storage.owner_user_id,
            cc.storage.conversation_id,
        );
        if sender_live_binding.is_none() {
            return ToolRun::RefusedBeforeEntry {
                reason: "Sender conversation is not the live bound project lead; rebound or ordinary conversations cannot send cross-project messages".into(),
            };
        }
        if !recipient_is_lead {
            return ToolRun::RefusedBeforeEntry {
                reason: "A project lead cannot address another project's Worker or non-lead conversation across projects; message that project's bound lead instead".into(),
            };
        }
        if let Some(root) = cc.data_root {
            let wd = watchdog_home_path(root, cc.storage.owner_user_id);
            if recipient_project == wd || sender_project == wd {
                return ToolRun::Finished {
                    output: "Error: Watchdog is not a project lead and cannot participate in cross-project mailbox messaging".into(),
                    is_error: true,
                };
            }
        }
    }

    let idempotency_key = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("call:{}", cc.storage.call_id));
    let kind = args
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("reference");
    let mut submit_args = json!({
        "content": content,
        "idempotency_key": idempotency_key,
        "kind": kind,
    });
    if let Some(rt) = args.get("reply_to").and_then(Value::as_str) {
        submit_args["reply_to"] = json!(rt);
    }
    if let Some(atts) = args.get("attachments") {
        submit_args["attachments"] = atts.clone();
    }

    let mailbox = tofu_turn_lifecycle::project_domain::mailbox_binding_key(
        cc.storage.owner_user_id as i64,
        &recipient_project,
        &recipient_conv_id,
    );
    let binding = mailbox_binding_value(
        cc.storage.owner_user_id,
        &recipient_project,
        &recipient_conv_id,
    );
    let max_chars = tofu_turn_lifecycle::project_mailbox_write::limit("messageChars");
    let max_bytes = tofu_turn_lifecycle::project_mailbox_write::limit("messageBytes");
    let prepared = match tofu_turn_lifecycle::project_domain::prepare_submit_message(
        &mailbox,
        cc.storage.conversation_id,
        &submit_args,
        cc.storage.task_id,
        if cross_project { &sender_project } else { "" },
        now_unix_ms() as i64,
        max_chars,
        max_bytes,
    ) {
        Ok(p) => p,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error preparing project message: {}", err.message),
                is_error: true,
            };
        }
    };

    let store = StorageV2MailboxStore {
        client: cc.storage.client,
        owner: cc.storage.owner_user_id,
    };
    let receipt = match tofu_turn_lifecycle::project_mailbox_write::append(
        &store, &mailbox, &binding, &prepared,
    ) {
        Ok(rec) => rec,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error appending project message: {}", err.diagnostic()),
                is_error: true,
            };
        }
    };

    // Safely wake/steer recipient lead (nonhuman `virtual_user`) when messaging
    // another project lead or Global Router.
    let mut wake_delivery = Value::Null;
    if recipient_is_lead && recipient_conv_id != cc.storage.conversation_id {
        let router_home = cc
            .data_root
            .map(|r| router_home_path(r, cc.storage.owner_user_id));
        let recipient_role = if router_home.as_deref() == Some(recipient_project.as_str()) {
            "global_router_l0"
        } else {
            "project_coordinator_l1"
        };
        let recipient_model = resolve_conversation_model(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_conv_id,
            Some(cc.storage.conversation_id),
            cc.data_root,
        )
        .unwrap_or_else(|| "default".to_owned());
        let recipient_doc = read_conversation_doc(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_conv_id,
            false,
        )
        .ok();
        let wake_cfg = build_wake_execution_config(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_model,
            recipient_role,
            &recipient_project,
            recipient_doc.as_ref(),
            cc.data_root,
        );
        let mut notice = tofu_turn_lifecycle::project_domain::render_wake_notice(1);
        if let Some(hygiene) = board_hygiene_wake_notice(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_project,
            &recipient_conv_id,
        ) {
            notice.push_str("\n\n");
            notice.push_str(&hygiene);
        }
        let msg_id = prepared["message_id"].as_str().unwrap_or("");
        let now_ms = now_unix_ms() as i64;
        let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
            owner_user_id: cc.storage.owner_user_id as i64,
            target_conv_id: recipient_conv_id.clone(),
            semantic_key: format!(
                "project_msg:{}:{recipient_conv_id}",
                cc.storage.conversation_id
            ),
            kind: tofu_contracts::lead_inbox::LeadInboxKind::ProjectMessage,
            priority: tofu_contracts::lead_inbox::LeadInboxKind::ProjectMessage.default_priority(),
            source_conv_id: Some(cc.storage.conversation_id.to_owned()),
            subject_id: msg_id.to_owned(),
            title: format!("Project message from {sender_project}"),
            summary: notice.clone(),
            payload: json!({
                "messageId": msg_id,
                "senderConversationId": cc.storage.conversation_id,
                "senderProjectPath": sender_project,
                "recipientProjectPath": recipient_project,
            }),
            coalesced_count: 1,
            first_seen_ms: now_ms,
            last_seen_ms: now_ms,
            state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
            consumed_by_turn_id: None,
            consumed_at_ms: None,
        };
        let wake_cmd = format!(
            "project-message-wake:{}",
            sha256_hex(
                format!("{}:{recipient_conv_id}:{msg_id}", cc.storage.owner_user_id).as_bytes()
            )
        );
        if let Ok(res) = crate::engine::tools::lead_inbox::deliver_or_coalesce_lead_wake(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_conv_id,
            inbox_item,
            &format!("Project message from {sender_project}"),
            &notice,
            wake_cfg,
            &wake_cmd,
        ) {
            wake_delivery = res["delivery"].clone();
        }
    }

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "namespace": PROJECT_MAILBOX_NAMESPACE,
            "message_id": prepared["message_id"],
            "conversation_id": recipient_conv_id,
            "project_path": recipient_project,
            "wake_delivery": wake_delivery,
            "message": receipt,
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_get_project_messages(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let direction = args
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("incoming");
    let message_id_filter = args
        .get("message_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let before_id = args
        .get("before_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let unread_only = args
        .get("unread_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;

    let (target_conv, target_project) = match direction {
        "outgoing" => {
            let Some(conv_id) = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: "Error: get_project_messages(direction=\"outgoing\") requires `conversation_id`"
                        .into(),
                    is_error: true,
                };
            };
            let proj = args
                .get("project_path")
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    resolve_lead_binding_for_conversation(
                        cc.storage.client,
                        cc.storage.owner_user_id,
                        conv_id,
                    )
                    .map(|(p, _)| p)
                })
                .unwrap_or_else(|| effective_project_path(cc, args));
            (conv_id.to_owned(), proj)
        }
        _ => {
            let conv_id = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(cc.storage.conversation_id)
                .to_owned();
            let proj = effective_project_path(cc, args);
            (conv_id, proj)
        }
    };

    let (mailbox, head, _) = match absorb_mailbox_arrivals(
        cc.storage.client,
        cc.storage.owner_user_id,
        &target_project,
        &target_conv,
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading project messages: {err}"),
                is_error: true,
            };
        }
    };

    let mut msgs =
        load_all_mailbox_messages(cc.storage.client, cc.storage.owner_user_id, &mailbox, &head);
    if direction == "outgoing" {
        msgs.retain(|m| {
            m.get("sender").and_then(Value::as_str) == Some(cc.storage.conversation_id)
        });
    }
    if let Some(mid) = message_id_filter {
        msgs.retain(|m| m.get("id").and_then(Value::as_str) == Some(mid));
    }
    if unread_only {
        msgs.retain(|m| m.get("state").and_then(Value::as_str) == Some("submitted"));
    }
    if let Some(bid) = before_id {
        if let Some(pos) = msgs
            .iter()
            .position(|m| m.get("id").and_then(Value::as_str) == Some(bid))
        {
            msgs.truncate(pos);
        }
    }
    let total = msgs.len();
    let start = total.saturating_sub(limit);
    let slice = msgs[start..].to_vec();
    let next_before_id = if start > 0 {
        slice
            .first()
            .and_then(|m| m.get("id"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    ToolRun::Finished {
        output: json!({
            "namespace": PROJECT_MAILBOX_NAMESPACE,
            "direction": direction,
            "count": slice.len(),
            "messages": slice,
            "next_before_id": next_before_id,
        })
        .to_string(),
        is_error: false,
    }
}

/// Applies a decision to one stored mailbox message record. A malformed stored
/// record yields the typed `invalid_message_record` error instead of panicking
/// on a non-object message value.
pub(in crate::engine::tools) fn apply_message_decision(
    msg: &mut Value,
    decision: &str,
    note: &str,
    current_rev: i64,
) -> std::result::Result<Value, &'static str> {
    let Some(obj) = msg.as_object_mut() else {
        return Err("invalid_message_record");
    };
    obj.insert("decision".into(), json!(decision));
    obj.insert("decisionNote".into(), json!(note));
    obj.insert("decisionAuto".into(), json!(false));
    obj.insert("revision".into(), json!(current_rev + 1));
    obj.insert("decidedAtMs".into(), json!(now_unix_ms()));
    Ok(Value::Object(obj.clone()))
}

pub(in crate::engine::tools) fn tool_consider_project_message(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(msg_id) = args
        .get("message_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: consider_project_message requires `message_id`".into(),
            is_error: true,
        };
    };
    let decision = args
        .get("decision")
        .or_else(|| args.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !matches!(decision, "accepted" | "rejected" | "deferred" | "conflict") {
        return ToolRun::Finished {
            output: format!(
                "Error: consider_project_message `decision` must be one of accepted, rejected, deferred, conflict (got {decision:?})"
            ),
            is_error: true,
        };
    }
    let note = args.get("note").and_then(Value::as_str).unwrap_or("");
    let expected_revision = args.get("expected_revision").and_then(Value::as_i64);
    let project_path = effective_project_path(cc, args);
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();

    let (mailbox, mut head, head_ver) = match absorb_mailbox_arrivals(
        cc.storage.client,
        cc.storage.owner_user_id,
        &project_path,
        cc.storage.conversation_id,
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading mailbox: {err}"),
                is_error: true,
            };
        }
    };

    // Try open segment first.
    if let Some(open) = head.get_mut("open").and_then(Value::as_array_mut) {
        if let Some(msg) = open
            .iter_mut()
            .find(|m| m.get("id").and_then(Value::as_str) == Some(msg_id))
        {
            let current_rev = msg.get("revision").and_then(Value::as_i64).unwrap_or(1);
            if let Some(exp) = expected_revision {
                if exp != current_rev {
                    return ToolRun::Finished {
                        output: json!({
                            "error": "revision_conflict",
                            "message_id": msg_id,
                            "expected_revision": exp,
                            "current_revision": current_rev,
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
            }
            let updated_msg = match apply_message_decision(msg, decision, note, current_rev) {
                Ok(updated) => updated,
                Err(code) => {
                    return ToolRun::Finished {
                        output: json!({"error": code, "message_id": msg_id}).to_string(),
                        is_error: true,
                    }
                }
            };
            return match record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                ns,
                &mailbox,
                head,
                Some(head_ver),
                &cc.storage.cmd_id(&format!("consider-msg:{msg_id}")),
            ) {
                Ok(_) => ToolRun::Finished {
                    output: json!({"ok": true, "message": updated_msg}).to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error updating message: {err}"),
                    is_error: true,
                },
            };
        }
    }

    // Check sealed segments via locator.
    let loc_key = format!("{mailbox}:message:{msg_id}");
    if let Ok(loc_row) = record_get(cc.storage.client, cc.storage.owner_user_id, ns, &loc_key) {
        if let Some(seg) = loc_row["value"]["segment"].as_u64() {
            let seg_key = format!("{mailbox}:segment:{seg}");
            if let Ok(seg_row) =
                record_get(cc.storage.client, cc.storage.owner_user_id, ns, &seg_key)
            {
                let seg_ver = seg_row.get("version").and_then(Value::as_u64);
                let mut seg_doc = seg_row["value"].clone();
                if let Some(msgs) = seg_doc.get_mut("messages").and_then(Value::as_array_mut) {
                    if let Some(msg) = msgs
                        .iter_mut()
                        .find(|m| m.get("id").and_then(Value::as_str) == Some(msg_id))
                    {
                        let current_rev = msg.get("revision").and_then(Value::as_i64).unwrap_or(1);
                        if let Some(exp) = expected_revision {
                            if exp != current_rev {
                                return ToolRun::Finished {
                                    output: json!({
                                        "error": "revision_conflict",
                                        "message_id": msg_id,
                                        "expected_revision": exp,
                                        "current_revision": current_rev,
                                    })
                                    .to_string(),
                                    is_error: true,
                                };
                            }
                        }
                        let updated_msg =
                            match apply_message_decision(msg, decision, note, current_rev) {
                                Ok(updated) => updated,
                                Err(code) => {
                                    return ToolRun::Finished {
                                        output: json!({"error": code, "message_id": msg_id})
                                            .to_string(),
                                        is_error: true,
                                    }
                                }
                            };
                        return match record_put(
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            ns,
                            &seg_key,
                            seg_doc,
                            seg_ver,
                            &cc.storage.cmd_id(&format!("consider-seg-msg:{msg_id}")),
                        ) {
                            Ok(_) => ToolRun::Finished {
                                output: json!({"ok": true, "message": updated_msg}).to_string(),
                                is_error: false,
                            },
                            Err(err) => ToolRun::Finished {
                                output: format!("Error updating sealed message: {err}"),
                                is_error: true,
                            },
                        };
                    }
                }
            }
        }
    }

    ToolRun::Finished {
        output: json!({"error": "message_not_found", "message_id": msg_id}).to_string(),
        is_error: true,
    }
}

pub(in crate::engine::tools) fn review_loop_key(
    owner: u64,
    project_path: &str,
    loop_id: &str,
) -> String {
    let prefix = tofu_turn_lifecycle::domain_batch2_ops::review_loop_prefix(
        owner as i64,
        &normalize_project_path(project_path),
    );
    format!("{prefix}{loop_id}")
}

pub(in crate::engine::tools) fn validate_review_config(review: &Value) -> Result<Value, String> {
    let validated =
        tofu_turn_lifecycle::review_loops::validate_spec(review).map_err(|e| e.message)?;
    let reviewers = validated["reviewers"]
        .as_array()
        .ok_or_else(|| "review.reviewers must be a non-empty list".to_owned())?;
    if reviewers.is_empty() {
        return Err("review.reviewers must contain at least one reviewer".to_owned());
    }
    for reviewer in reviewers {
        let role = reviewer["role"].as_str().unwrap_or("");
        if !matches!(role, "correctness" | "overclaim" | "references" | "custom") {
            return Err(format!(
                "review.reviewers: unsupported reviewer role {role:?} (expected correctness, overclaim, references, or custom)"
            ));
        }
    }
    Ok(validated)
}

pub(in crate::engine::tools) fn build_review_loop_scope(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    project_path: &str,
) -> Value {
    let norm_proj = normalize_project_path(project_path);
    let binding_rev = record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &norm_proj),
    )
    .ok()
    .and_then(|row| row.get("version").and_then(Value::as_u64));
    json!({
        "user_id": owner,
        "project_path": norm_proj,
        "conversation_id": coordinator_id,
        "tenant_id": client.tenant_id(),
        "binding_revision": binding_rev,
    })
}

pub(in crate::engine::tools) fn assignment_to_review_worker_view(doc: &Value) -> Value {
    let status = doc["status"].as_str().unwrap_or("pending");
    let revoked = status == "cancelled";
    let attempt_id = doc
        .get("settled_attempt_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            doc.get("attempt_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    json!({
        "revoked": revoked,
        "checkpointSha": doc.get("head_commit").cloned().unwrap_or(Value::Null),
        "execution": {
            "status": status,
            "attemptId": if attempt_id.is_empty() { Value::Null } else { json!(attempt_id) },
            "result": {
                "content": doc.get("final_answer").and_then(Value::as_str).unwrap_or(""),
            }
        }
    })
}

pub(in crate::engine::tools) fn verify_reviewer_facts_in_storage(
    client: &StorageV2Client,
    owner: u64,
    rev_conv_id: &str,
    facts: &[(String, i64)],
) -> Result<(), String> {
    if facts.is_empty() {
        return Ok(());
    }
    let tenant_str = client.tenant_id().map(|id| id.to_string());
    let scoped = tofu_contracts::working_facts_records::ScopedRecord::new(
        owner,
        tenant_str.as_deref(),
        rev_conv_id,
        sha256_hex,
    );
    let req = scoped.request();
    let row = client
        .query("record.get", Some(&req), None, None)
        .map_err(|err| {
            format!(
                "failed to read reviewer working facts for REVIEW_FACT verification: {}",
                err.diagnostic()
            )
        })?;
    let view = scoped
        .view(&row)
        .map_err(|err| format!("reviewer working facts record is unreadable: {err:?}"))?
        .ok_or_else(|| {
            "reviewer conversation has no recorded working facts to back cited REVIEW_FACT entries"
                .to_owned()
        })?;
    let stored_facts = view
        .document
        .get("facts")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            "reviewer working facts record is missing its `facts` map for REVIEW_FACT verification"
                .to_owned()
        })?;
    let all_certified = facts.iter().all(|(id, rev)| {
        stored_facts.get(id).is_some_and(|fact| {
            let matches_rev = fact.get("revision").and_then(Value::as_i64) == Some(*rev);
            let is_observation = fact.get("kind").and_then(Value::as_str) != Some("derived");
            matches_rev && is_observation
        })
    });
    if !all_certified {
        return Err(
            "every cited REVIEW_FACT id@revision must match a current observed working fact in the reviewer conversation".to_owned(),
        );
    }
    Ok(())
}
