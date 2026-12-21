use serde_json::{json, Map, Value};

use crate::engine::storage_v2::{active_human_steers, human_steer_record};
use crate::engine::tools::coordination_runtime::{
    binding_key, enqueue_or_steer_live_turn, normalize_project_path, now_iso, now_unix_ms,
    record_get, record_list_all, record_put, resolve_conversation_model, router_home_path,
    sha256_hex, watchdog_home_path, CoordinationContext, COORDINATION_BINDING_NAMESPACE,
    QUESTIONS_NAMESPACE,
};
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

use super::router_projects::*;
use super::*;

pub(super) fn find_standing_instruction(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    id: &str,
) -> Result<Option<(String, Value, Option<u64>)>, String> {
    let prefixed = owner_prefixed_key(owner, id);
    let r = record_get(client, owner, INSTRUCTION_NAMESPACE, &prefixed)?;
    if r.get("value").is_some_and(Value::is_object) {
        return Ok(Some((
            prefixed,
            r["value"].clone(),
            r.get("version").and_then(Value::as_u64),
        )));
    }
    if prefixed != id {
        let legacy = record_get(client, owner, INSTRUCTION_NAMESPACE, id)?;
        if legacy.get("value").is_some_and(Value::is_object) {
            return Ok(Some((
                id.to_owned(),
                legacy["value"].clone(),
                legacy.get("version").and_then(Value::as_u64),
            )));
        }
    }
    Ok(None)
}

fn normalize_excerpt_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' => '-',
        '，' | '、' => ',',
        '。' => '.',
        '：' => ':',
        '；' => ';',
        '？' => '?',
        '！' => '!',
        '（' => '(',
        '）' => ')',
        '【' => '[',
        '】' => ']',
        '\u{FF01}'..='\u{FF5E}' => char::from_u32((ch as u32) - 0xFEE0).unwrap_or(ch),
        other => other,
    }
}

fn is_excerpt_punct(ch: char) -> bool {
    matches!(
        ch,
        ',' | '.' | ':' | ';' | '?' | '!' | '(' | ')' | '[' | ']' | '"' | '\'' | '-'
    )
}

/// Normalize whitespace and punctuation runs into `(normalized_char, orig_start_byte, orig_end_byte)`
/// so a slightly reformatted excerpt (collapsed whitespace, smart/ASCII quotes,
/// fullwidth/halfwidth punctuation spacing) can deterministically locate the
/// exact verbatim span in the verified human source text.
fn normalized_char_spans(text: &str) -> Vec<(char, usize, usize)> {
    let mut raw: Vec<(char, usize, usize)> = Vec::with_capacity(text.len());
    let mut iter = text.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        if ch.is_whitespace() {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_start, next_ch)) = iter.peek() {
                if next_ch.is_whitespace() {
                    end = next_start + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            if !raw.is_empty() {
                raw.push((' ', start, end));
            }
        } else {
            raw.push((normalize_excerpt_char(ch), start, start + ch.len_utf8()));
        }
    }
    while matches!(raw.last(), Some((' ', _, _))) {
        raw.pop();
    }
    // Drop spaces immediately adjacent to punctuation so fullwidth CJK
    // punctuation ("Alpha：第一阶段") and ASCII punctuation ("Alpha: 第一阶段")
    // normalize identically while preserving exact byte offsets into `text`.
    let mut out: Vec<(char, usize, usize)> = Vec::with_capacity(raw.len());
    for i in 0..raw.len() {
        if raw[i].0 == ' ' {
            let prev_is_punct = i > 0 && is_excerpt_punct(raw[i - 1].0);
            let next_is_punct = i + 1 < raw.len() && is_excerpt_punct(raw[i + 1].0);
            if prev_is_punct || next_is_punct {
                continue;
            }
        }
        out.push(raw[i]);
    }
    out
}

/// Locate `excerpt` inside verified human `source`, tolerating whitespace and
/// punctuation normalization only, and ALWAYS returning the exact verbatim slice
/// from `source` to preserve R2 human-authority auditability.
pub(super) fn find_normalized_verbatim_span(source: &str, excerpt: &str) -> Option<String> {
    if excerpt.is_empty() {
        return None;
    }
    if source.contains(excerpt) {
        return Some(excerpt.to_owned());
    }
    let norm_src = normalized_char_spans(source);
    let norm_needle: Vec<char> = normalized_char_spans(excerpt)
        .into_iter()
        .map(|(c, _, _)| c)
        .collect();
    if norm_needle.is_empty() || norm_needle.len() > norm_src.len() {
        return None;
    }
    for start_idx in 0..=norm_src.len() - norm_needle.len() {
        let matched = norm_needle
            .iter()
            .enumerate()
            .all(|(offset, &needle_ch)| norm_src[start_idx + offset].0 == needle_ch);
        if matched {
            let byte_start = norm_src[start_idx].1;
            let byte_end = norm_src[start_idx + norm_needle.len() - 1].2;
            return source.get(byte_start..byte_end).map(str::to_owned);
        }
    }
    None
}

pub(super) fn find_proactive_question_record(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    guidance_id: &str,
) -> Result<Option<(String, Value, Option<u64>)>, String> {
    let canonical_key = format!("{owner}:{coordinator_id}:{guidance_id}");
    let direct = record_get(client, owner, QUESTIONS_NAMESPACE, &canonical_key)?;
    if direct.get("value").is_some_and(Value::is_object) {
        return Ok(Some((
            canonical_key,
            direct["value"].clone(),
            direct.get("version").and_then(Value::as_u64),
        )));
    }
    // Check router's own questions or other owner-prefixed records.
    if let Ok(rows) = record_list_all(
        client,
        owner,
        QUESTIONS_NAMESPACE,
        Some(&format!("{owner}:")),
    ) {
        for row in rows {
            let v = &row["value"];
            if v["guidanceId"].as_str() == Some(guidance_id)
                || v["id"].as_str() == Some(guidance_id)
            {
                let key = row
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or(&canonical_key)
                    .to_owned();
                return Ok(Some((
                    key,
                    v.clone(),
                    row.get("version").and_then(Value::as_u64),
                )));
            }
        }
    }
    // Legacy unprefixed fallback.
    let legacy = record_get(client, owner, QUESTIONS_NAMESPACE, guidance_id)?;
    if legacy.get("value").is_some_and(Value::is_object) {
        return Ok(Some((
            guidance_id.to_owned(),
            legacy["value"].clone(),
            legacy.get("version").and_then(Value::as_u64),
        )));
    }
    Ok(None)
}

#[allow(dead_code)]
pub(super) fn find_proactive_question(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    guidance_id: &str,
) -> Result<Option<Value>, String> {
    Ok(
        find_proactive_question_record(client, owner, coordinator_id, guidance_id)?
            .map(|(_, val, _)| val),
    )
}

pub(in crate::engine::tools) fn tool_route_to_project(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role != SessionRole::GlobalRouterL0 {
        return ToolRun::RefusedBeforeEntry {
            reason: "route_to_project requires GlobalRouterL0".into(),
        };
    }
    let owner = cc.storage.owner_user_id;
    let Some(raw_path) = args
        .get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: route_to_project requires `project_path`".into(),
            is_error: true,
        };
    };
    let norm = normalize_project_path(raw_path);

    // Reject reserved system paths (`router_home` / `.tofu-watchdog`).
    if let Some(root) = cc.data_root {
        if norm == router_home_path(root, owner) || norm == watchdog_home_path(root, owner) {
            return ToolRun::Finished {
                output: json!({
                    "error": "system_path_not_routable",
                    "project_path": norm,
                    "detail": "System paths (router home and .tofu-watchdog) cannot be targets of route_to_project.",
                })
                .to_string(),
                is_error: true,
            };
        }
    }

    let key = binding_key(owner, &norm);
    let row = match record_get(cc.storage.client, owner, COORDINATION_BINDING_NAMESPACE, &key) {
        Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({
                    "error": "project_not_registered",
                    "project_path": norm,
                    "hint": "Call router_project(action=\"register\" or \"create\", project_path=...) first."
                })
                .to_string(),
                is_error: true,
            }
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading project binding: {err}"),
                is_error: true,
            }
        }
    };
    let Some(coord_conv) = row["value"]["conversationId"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: target project binding has no Coordinator conversationId".into(),
            is_error: true,
        };
    };
    if coord_conv == cc.storage.conversation_id {
        return ToolRun::Finished {
            output: json!({
                "error": "self_route_forbidden",
                "detail": "Global Router cannot route a turn into itself.",
            })
            .to_string(),
            is_error: true,
        };
    }

    // Reject paused or archived projects (check both `project.dispatch` and binding).
    let dispatch_lc = read_project_dispatch_lifecycle(cc.storage.client, owner, &norm);
    let binding_lc = row["value"]["lifecycleState"].as_str().unwrap_or("active");
    let effective_lc = dispatch_lc.as_deref().unwrap_or(binding_lc);
    if matches!(effective_lc, "paused" | "archived") || matches!(binding_lc, "paused" | "archived")
    {
        return ToolRun::Finished {
            output: json!({
                "error": "project_not_active",
                "project_path": norm,
                "status": if matches!(effective_lc, "paused" | "archived") { effective_lc } else { binding_lc },
                "detail": "Cannot route work to a paused or archived project; resume it with owner authorization first.",
            })
            .to_string(),
            is_error: true,
        };
    }
    let binding_rev = row["version"].as_u64().unwrap_or(1);

    let owner_excerpt = args
        .get("owner_excerpt")
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let note = args
        .get("note")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let directive = args
        .get("directive")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let combined_note: Option<String> = match (note, directive) {
        (Some(n), Some(d)) => Some(format!("{n}\n\n[Router directive]\n{d}")),
        (Some(n), None) => Some(n.to_owned()),
        (None, Some(d)) => Some(format!("[Router directive]\n{d}")),
        (None, None) => None,
    };
    let source_turn = args
        .get("source_turn_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let source_steer = args
        .get("source_steer_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let instruction_id = args
        .get("instruction_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let answers_q = args
        .get("answers_question_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut forwarded = Map::new();
    forwarded.insert("conversationId".into(), json!(cc.storage.conversation_id));
    let mut trigger = Map::new();
    let mut forwarded_images: Vec<Value> = Vec::new();
    let mut forwarded_attachments: Vec<Value> = Vec::new();
    let mut resolved_text: Option<String> = None;
    let mut forward_as_human = false;

    // 1. Resolve `instruction_id` from durable `router.instruction.v1` storage.
    // Per docs/ROUTER.md R4, standing instructions forward as nonhuman input
    // (`virtual_user`) and never widen into fresh human authority.
    if let Some(iid) = instruction_id {
        let instr = match find_standing_instruction(cc.storage.client, owner, iid) {
            Ok(Some((_, doc, _))) => doc,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({
                        "error": "instruction_not_found",
                        "instruction_id": iid,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading standing instruction {iid}: {err}"),
                    is_error: true,
                };
            }
        };
        let state = instr["state"]
            .as_str()
            .or_else(|| instr["status"].as_str())
            .unwrap_or("active");
        if state != "active" {
            return ToolRun::Finished {
                output: json!({
                    "error": "instruction_not_active",
                    "instruction_id": iid,
                    "state": state,
                    "detail": "Standing instruction is paused or cancelled and cannot authorize forwarding.",
                })
                .to_string(),
                is_error: true,
            };
        }
        if let Some(instr_proj) = instr
            .get("projectPath")
            .or_else(|| instr.get("project_path"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .filter(|s| !s.is_empty())
        {
            if instr_proj != norm {
                return ToolRun::Finished {
                    output: json!({
                        "error": "instruction_project_mismatch",
                        "instruction_id": iid,
                        "instruction_project": instr_proj,
                        "target_project": norm,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
        }
        let body = instr
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let act = instr["action"].as_str().unwrap_or("").trim();
                let trig = instr["trigger"].as_str().unwrap_or("").trim();
                if !act.is_empty() && !trig.is_empty() {
                    Some(format!("When {trig}: {act}"))
                } else if !act.is_empty() {
                    Some(act.to_owned())
                } else {
                    None
                }
            });
        let Some(instr_text) = body else {
            return ToolRun::Finished {
                output: json!({
                    "error": "instruction_empty_body",
                    "instruction_id": iid,
                })
                .to_string(),
                is_error: true,
            };
        };
        let instr_source_turn = instr
            .get("sourceTurnId")
            .or_else(|| instr.get("source_turn_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(source_turn.unwrap_or("standing_instruction"));
        forwarded.insert("turnId".into(), json!(instr_source_turn));
        forwarded.insert("instructionId".into(), json!(iid));
        if let Some(st) = source_turn {
            trigger.insert("source_turn_id".into(), json!(st));
        }
        if let Some(ev) = args.get("event_id").and_then(Value::as_str) {
            trigger.insert("event_id".into(), json!(ev));
        }
        resolved_text = Some(instr_text);
    } else {
        // 2. Verify `source_turn_id` or `source_steer_id` against durable owner
        // input (`docs/ROUTER.md` R2). A model cannot mint human authority from
        // free-text `owner_excerpt` alone without a verified human source.
        if source_turn.is_none() && source_steer.is_none() {
            return ToolRun::Finished {
                output: json!({
                    "error": "owner_source_required",
                    "detail": "route_to_project requires `source_turn_id`, `source_steer_id`, or an active `instruction_id` (verbatim text alone cannot mint human authority).",
                })
                .to_string(),
                is_error: true,
            };
        }

        // The live reply Turn executing this tool call owns the active human
        // steers committed while the owner was being answered. Read it once so
        // a bare `source_steer_id` resolves here and an active steer excerpt
        // can be matched deterministically.
        let current_reply_turn = if cc.storage.turn_id.trim().is_empty() {
            None
        } else {
            cc.storage
                .client
                .query(
                    "turn.get",
                    json!({
                        "conversation_id": cc.storage.conversation_id,
                        "user_id": owner,
                        "turn_id": cc.storage.turn_id,
                        "include_projection": true,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .ok()
                .filter(Value::is_object)
        };
        let current_reply_turn_id = current_reply_turn
            .as_ref()
            .and_then(|turn| turn.get("turnId").and_then(Value::as_str))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or(cc.storage.turn_id)
            .to_owned();
        let reply_active_steers = current_reply_turn
            .as_ref()
            .map(|turn| active_human_steers(turn, owner))
            .unwrap_or_default();
        let active_steer_ids: Vec<String> = reply_active_steers
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        if let Some(tid) = source_turn.filter(|_| source_steer.is_none()) {
            forwarded.insert("turnId".into(), json!(tid));
            let turn_query = json!({
                "conversation_id": cc.storage.conversation_id,
                "user_id": owner,
                "turn_id": tid,
                "include_projection": true,
            });
            let turn_doc = match cc.storage.client.query(
                "turn.get",
                turn_query.as_object(),
                None,
                None,
            ) {
                Ok(doc) if doc.is_object() => doc,
                Ok(_) => {
                    return ToolRun::Finished {
                        output: json!({
                            "error": "source_turn_not_found",
                            "source_turn_id": tid,
                            "detail": "The named source_turn_id does not exist in this conversation.",
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error reading source_turn_id {tid}: {}", err.diagnostic()),
                        is_error: true,
                    };
                }
            };
            let actor = turn_doc.get("actor").and_then(Value::as_str).unwrap_or("");
            if actor != "human" {
                return ToolRun::Finished {
                    output: json!({
                        "error": "source_turn_not_human",
                        "source_turn_id": tid,
                        "actor": actor,
                        "detail": "Only the owner's own human turns may be forwarded as project authorization.",
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            let proj = turn_doc.get("projection").unwrap_or(&Value::Null);
            if proj
                .pointer("/origin/forwardedFrom")
                .is_some_and(|v| !v.is_null())
            {
                return ToolRun::Finished {
                    output: json!({
                        "error": "cannot_reforward",
                        "source_turn_id": tid,
                        "detail": "A forwarded turn cannot be forwarded again.",
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            let source_content = proj
                .get("originalContent")
                .or_else(|| proj.get("content"))
                .and_then(Value::as_str)
                .map(tofu_channels_router::router::relay_forwarding::strip_router_evidence)
                .unwrap_or_default();
            if let Some(imgs) = proj.get("images").and_then(Value::as_array) {
                forwarded_images.extend(imgs.iter().cloned());
            }
            if let Some(atts) = proj.get("attachments").and_then(Value::as_array) {
                forwarded_attachments.extend(atts.iter().cloned());
            }
            if let Some(excerpt) = owner_excerpt {
                if let Some(verbatim_quote) =
                    find_normalized_verbatim_span(&source_content, excerpt)
                {
                    forwarded.insert(
                        "excerpt".into(),
                        json!(sha256_hex(verbatim_quote.as_bytes())),
                    );
                    forwarded.insert("sourceQuote".into(), json!(verbatim_quote));
                    resolved_text = Some(verbatim_quote);
                    forward_as_human = true;
                } else {
                    // A stale source_turn_id from the turn that started this
                    // reply must not hide a live owner steer: when exactly one
                    // active human steer on the current reply contains the
                    // excerpt (exact or formatting-normalized), resolve that
                    // steer record deterministically using its verbatim span.
                    let excerpt_matches: Vec<(String, String)> = reply_active_steers
                        .iter()
                        .filter_map(|(id, text)| {
                            find_normalized_verbatim_span(text, excerpt)
                                .map(|span| (id.clone(), span))
                        })
                        .collect();
                    if excerpt_matches.len() == 1 {
                        let (matched_id, matched_quote) = &excerpt_matches[0];
                        forwarded.insert("steerId".into(), json!(matched_id.clone()));
                        forwarded.insert("turnId".into(), json!(current_reply_turn_id));
                        forwarded.insert(
                            "excerpt".into(),
                            json!(sha256_hex(matched_quote.as_bytes())),
                        );
                        forwarded.insert("sourceQuote".into(), json!(matched_quote.clone()));
                        resolved_text = Some(matched_quote.clone());
                        forward_as_human = true;
                    } else {
                        let mut error = json!({
                            "error": "owner_excerpt_mismatch",
                            "source_turn_id": tid,
                            "active_steer_ids": active_steer_ids.clone(),
                            "detail": "owner_excerpt must match a verbatim span of the owner's source turn or of one active owner steer on this reply (or omit owner_excerpt to forward the full verified human turn); pass that steer's id as source_steer_id.",
                        });
                        if active_steer_ids.len() == 1 {
                            error["active_steer_id"] = json!(active_steer_ids[0].clone());
                        }
                        if excerpt_matches.len() > 1 {
                            error["matched_steer_ids"] = json!(excerpt_matches
                                .iter()
                                .map(|(id, _)| id.clone())
                                .collect::<Vec<_>>());
                        }
                        return ToolRun::Finished {
                            output: error.to_string(),
                            is_error: true,
                        };
                    }
                }
            } else if !source_content.trim().is_empty() {
                let verbatim = source_content.trim().to_owned();
                forwarded.insert("sourceQuote".into(), json!(verbatim));
                resolved_text = Some(verbatim);
                forward_as_human = true;
            }
        }
        if let Some(sid) = source_steer {
            forwarded.insert("steerId".into(), json!(sid));
            // Locate the commit record: the current reply Turn first (a live
            // steer), then the named source Turn, then any Turn in the
            // conversation. Only a verified human steer can authorize a forward.
            let find_steer_in_turn = |t: &Value| -> Option<Value> {
                t.pointer("/projection/_userSteerInjects")
                    .and_then(Value::as_array)
                    .and_then(|steers| {
                        steers
                            .iter()
                            .find(|s| {
                                s.get("commandId").and_then(Value::as_str) == Some(sid)
                                    || s.get("blockId")
                                        .and_then(Value::as_str)
                                        .is_some_and(|b| b.ends_with(sid))
                            })
                            .cloned()
                    })
            };
            let containing_turn_id = |turn: &Value| -> Option<String> {
                turn.get("turnId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            };
            let mut located: Option<(Value, String)> =
                current_reply_turn.as_ref().and_then(|reply| {
                    find_steer_in_turn(reply).map(|record| (record, current_reply_turn_id.clone()))
                });
            if located.is_none() {
                if let Some(tid) = source_turn {
                    if tid != current_reply_turn_id {
                        if let Ok(turn) = cc.storage.client.query(
                            "turn.get",
                            json!({
                                "conversation_id": cc.storage.conversation_id,
                                "user_id": owner,
                                "turn_id": tid,
                                "include_projection": true,
                            })
                            .as_object(),
                            None,
                            None,
                        ) {
                            if let Some(record) = find_steer_in_turn(&turn) {
                                let turn_id =
                                    containing_turn_id(&turn).unwrap_or_else(|| tid.to_owned());
                                located = Some((record, turn_id));
                            }
                        }
                    }
                }
            }
            if located.is_none() {
                located = cc
                    .storage
                    .client
                    .query(
                        "turn.list",
                        json!({
                            "conversation_id": cc.storage.conversation_id,
                            "user_id": owner,
                            "include_projection": true,
                        })
                        .as_object(),
                        None,
                        None,
                    )
                    .ok()
                    .and_then(|res| {
                        let turns = res
                            .as_array()
                            .or_else(|| res.get("items").and_then(Value::as_array))
                            .or_else(|| res.get("turns").and_then(Value::as_array))?;
                        turns.iter().rev().find_map(|turn| {
                            find_steer_in_turn(turn).map(|record| {
                                let turn_id = containing_turn_id(turn)
                                    .or_else(|| source_turn.map(str::to_owned))
                                    .unwrap_or_else(|| sid.to_owned());
                                (record, turn_id)
                            })
                        })
                    });
            }
            let Some((steer_rec, steer_turn_id)) = located else {
                return ToolRun::Finished {
                    output: json!({
                        "error": "source_steer_not_found",
                        "source_steer_id": sid,
                        "active_steer_ids": active_steer_ids.clone(),
                        "detail": "The named source_steer_id was not found on the current Turn.",
                    })
                    .to_string(),
                    is_error: true,
                };
            };
            let steer_actor = steer_rec
                .pointer("/author/actor")
                .and_then(Value::as_str)
                .unwrap_or("");
            if steer_actor != "human" {
                return ToolRun::Finished {
                    output: json!({
                        "error": "source_steer_not_human",
                        "source_steer_id": sid,
                        "actor": steer_actor,
                        "active_steer_ids": active_steer_ids.clone(),
                        "detail": "Only a human mid-reply steer may be forwarded as project authorization.",
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            let delivery_state = steer_rec
                .get("deliveryState")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some((_, steer_text)) = human_steer_record(&steer_rec, owner) else {
                if delivery_state == "queued" {
                    return ToolRun::Finished {
                        output: json!({
                            "error": "source_steer_not_active",
                            "source_steer_id": sid,
                            "deliveryState": delivery_state,
                            "detail": "This steer missed the current Turn and was requeued as the next request; forward that Turn instead.",
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
                return ToolRun::Finished {
                    output: json!({
                        "error": "source_steer_not_human",
                        "source_steer_id": sid,
                        "actor": steer_actor,
                        "active_steer_ids": active_steer_ids.clone(),
                        "detail": "Only a verified human mid-reply steer may be forwarded as project authorization.",
                    })
                    .to_string(),
                    is_error: true,
                };
            };
            let steer_text = steer_text.trim();
            forwarded.insert("turnId".into(), json!(steer_turn_id));
            if resolved_text.is_none() {
                if let Some(excerpt) = owner_excerpt {
                    let Some(verbatim_quote) = find_normalized_verbatim_span(steer_text, excerpt)
                    else {
                        let mut error = json!({
                            "error": "owner_excerpt_mismatch",
                            "source_steer_id": sid,
                            "active_steer_ids": active_steer_ids.clone(),
                            "detail": "owner_excerpt must match a verbatim span of the owner's steer (or omit owner_excerpt to forward the full verified steer).",
                        });
                        if active_steer_ids.len() == 1 {
                            error["active_steer_id"] = json!(active_steer_ids[0].clone());
                        }
                        return ToolRun::Finished {
                            output: error.to_string(),
                            is_error: true,
                        };
                    };
                    forwarded.insert(
                        "excerpt".into(),
                        json!(sha256_hex(verbatim_quote.as_bytes())),
                    );
                    forwarded.insert("sourceQuote".into(), json!(verbatim_quote));
                    resolved_text = Some(verbatim_quote);
                    forward_as_human = true;
                } else {
                    let verbatim = steer_text.to_owned();
                    forwarded.insert("sourceQuote".into(), json!(verbatim));
                    resolved_text = Some(verbatim);
                    forward_as_human = true;
                }
            }
        }
    }

    // Carry explicit attachments passed on tool args as well.
    if let Some(atts) = args.get("attachments").and_then(Value::as_array) {
        forwarded_attachments.extend(atts.iter().cloned());
    }
    if let Some(imgs) = args.get("images").and_then(Value::as_array) {
        forwarded_images.extend(imgs.iter().cloned());
    }

    let Some(body_text) = resolved_text.filter(|s| !s.trim().is_empty()) else {
        return ToolRun::Finished {
            output: "Error: route_to_project requires a non-empty verbatim `owner_excerpt`, a valid `source_turn_id`, or an active `instruction_id` (note alone cannot authorize work)".into(),
            is_error: true,
        };
    };

    if let Some(d) = directive {
        forwarded.insert("directive".into(), json!(d));
    }

    // 3. Resolve `answers_question_id` from `router.proactive.questions.v1`.
    let mut answered_question_record: Option<(String, String, Value, Option<u64>)> = None;
    if let Some(qid) = answers_q {
        match find_proactive_question_record(cc.storage.client, owner, coord_conv, qid) {
            Ok(Some((q_key, q_rec, q_ver))) => {
                let restated =
                    tofu_channels_router::router::relay_forwarding::question_restatement(&q_rec);
                forwarded.insert("questionId".into(), json!(qid));
                forwarded.insert(
                    "question".into(),
                    json!(if restated.is_empty() {
                        qid.to_owned()
                    } else {
                        restated
                    }),
                );
                answered_question_record = Some((qid.to_owned(), q_key, q_rec, q_ver));
            }
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({
                        "error": "question_not_found",
                        "answers_question_id": qid,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading question {qid}: {err}"),
                    is_error: true,
                };
            }
        }
    }

    let forwarded_turn_id = forwarded
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(cc.storage.turn_id)
        .to_owned();
    let forwarded_val = Value::Object(forwarded);
    let trigger_val = Value::Object(trigger);
    let msg_projection = tofu_channels_router::router::relay_forwarding::forwarded_message(
        &body_text,
        &forwarded_val,
        combined_note.as_deref(),
        &trigger_val,
        cc.storage.conversation_id,
        (!forwarded_images.is_empty()).then_some(forwarded_images.as_slice()),
        (!forwarded_attachments.is_empty()).then_some(forwarded_attachments.as_slice()),
    );
    let full_text = msg_projection["content"]
        .as_str()
        .unwrap_or(&body_text)
        .to_owned();

    let model = resolve_conversation_model(
        cc.storage.client,
        owner,
        coord_conv,
        Some(cc.storage.conversation_id),
        cc.data_root,
    )
    .unwrap_or_else(|| "default".to_owned());

    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!("project_coordinator_l1"));
    cfg.insert("projectPath".into(), json!(norm));
    cfg.insert("workspace".into(), json!(norm));
    cfg.insert("coordinatorBindingRevision".into(), json!(binding_rev));
    if let Some(root) = cc.data_root {
        let home = router_home_path(root, owner);
        if let Ok(router_row) = record_get(
            cc.storage.client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &home),
        ) {
            if let Some(router_rev) = router_row.get("version").and_then(Value::as_u64) {
                cfg.insert(
                    tofu_contracts::router_report_notice::ATTEMPT_DESTINATION.into(),
                    json!({
                        "owner": owner,
                        "projectPath": home,
                        "coordinatorId": cc.storage.conversation_id,
                        "bindingRevision": router_rev,
                    }),
                );
            }
        }
    }

    let cmd = args
        .get("idempotency_key")
        .and_then(Value::as_str)
        .map(|k| format!("route-proj:{coord_conv}:{k}"))
        .unwrap_or_else(|| cc.storage.cmd_id(&format!("route-proj:{coord_conv}")));
    let forward_actor = if forward_as_human {
        "human"
    } else {
        "virtual_user"
    };
    let forward_queue_kind = if forward_as_human { "real" } else { "peer_msg" };
    match enqueue_or_steer_live_turn(
        cc.storage.client,
        owner,
        coord_conv,
        &full_text,
        forward_actor,
        cfg,
        None,
        Some(msg_projection),
        false,
        true,
        forward_queue_kind,
        &cmd,
    ) {
        Ok(res) => {
            let mut question_closed = false;
            let mut closed_question_id: Option<String> = None;
            if let Some((qid, q_key, mut q_rec, q_ver)) = answered_question_record {
                let now_ms = now_unix_ms();
                let now_str = now_iso();
                if let Some(obj) = q_rec.as_object_mut() {
                    obj.insert("status".into(), json!("answered"));
                    obj.insert("answeredAt".into(), json!(now_ms));
                    obj.insert("answeredByTurnId".into(), json!(forwarded_turn_id));
                    obj.insert(
                        "answeredByRouterConvId".into(),
                        json!(cc.storage.conversation_id),
                    );
                    let excerpt_preview: String = body_text.chars().take(500).collect();
                    obj.insert("answerExcerpt".into(), json!(excerpt_preview));
                    obj.insert("updatedAt".into(), json!(now_str));
                    obj.insert("updatedAtMs".into(), json!(now_ms));
                }
                let q_cmd = cc.storage.cmd_id(&format!("answer-question:{qid}"));
                if record_put(
                    cc.storage.client,
                    owner,
                    QUESTIONS_NAMESPACE,
                    &q_key,
                    q_rec,
                    q_ver,
                    &q_cmd,
                )
                .is_ok()
                {
                    question_closed = true;
                }
                closed_question_id = Some(qid);
            }
            let mut out = json!({
                "ok": true,
                "project_path": norm,
                "coordinator_conversation_id": coord_conv,
                "delivery": res["delivery"],
                "forwarded_from": forwarded_val,
                "turn_id": res["turn"]["turnId"].as_str(),
                "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                "task_id": res["attempt"]["taskId"].as_str(),
                "queue_id": res["queue_id"],
            });
            if let Some(qid) = closed_question_id {
                out["answered_question_id"] = json!(qid);
                out["question_closed"] = json!(question_closed);
            }
            ToolRun::Finished {
                output: out.to_string(),
                is_error: false,
            }
        }
        Err(err) => ToolRun::Finished {
            output: format!("Error routing turn to project {norm}: {err}"),
            is_error: true,
        },
    }
}
