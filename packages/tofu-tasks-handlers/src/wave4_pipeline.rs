//! Wave 4 pure-Rust domain ops — Cluster 3:
//! `conv_message_builder/_transform.py`, `segments/_assemble.py`,
//! `tool_display/_dispatch.py` + `_mcp.py` + `_context.py`,
//! `executor/_execute.py` + `_effects.py` + `_file_recovery.py`,
//! `commit_round/_commit.py` + `_derive.py`.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::commit_round;
use crate::conv_message_builder;
use crate::error::{RpcError, RpcResult};
use crate::llm_fallback;
use crate::pipeline_ops;
use crate::segments;
use crate::tool_display;

const LLM_CANVAS_LINKS_POLICY_RAW: &str =
    include_str!("../../../contracts/llm_canvas_links_v1.json");

fn default_llm_canvas_policy() -> &'static Value {
    static POLICY: OnceLock<Value> = OnceLock::new();
    POLICY.get_or_init(|| {
        serde_json::from_str(LLM_CANVAS_LINKS_POLICY_RAW).unwrap_or_else(|_| json!({}))
    })
}

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(st)) => st.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Some(Value::String(st)) => !st.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(st)) => st.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_usize(v: Option<&Value>) -> Option<usize> {
    as_i64(v).and_then(|i| usize::try_from(i).ok())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn normalize_next_action(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect()
}

// ── 1. conv_message_builder/_transform.py ───────────────────────────────────

const SOURCE_FIELDS: &[&str] = &[
    "_turnId",
    "_sourceActor",
    "_initiator",
    "_isMeta",
    "_contextComposer",
    "_isVuDirective",
    "_isVirtualUser",
    "_isInboxInject",
    "_containsHumanSteer",
];

fn preserve_source_into(source: &Value, target: &mut Map<String, Value>) {
    let Some(sobj) = source.as_object() else {
        return;
    };
    for &key in SOURCE_FIELDS {
        if let Some(val) = sobj.get(key) {
            target.insert(key.to_string(), val.clone());
        }
    }
}

pub fn prepare_transform_plan(payload: &Value) -> Value {
    let raw_messages = payload
        .get("raw_messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let config = payload.get("config").unwrap_or(&Value::Null);
    let exclude_last = truthy(payload.get("exclude_last"));
    let prefix_messages = payload
        .get("prefix_messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut messages = prefix_messages.clone();
    let retained_count = messages.len();

    let resolved_user_id: Option<i64> = match payload.get("user_id") {
        Some(v) if !v.is_null() => as_i64(Some(v)).filter(|&id| id > 0),
        _ => as_i64(config.get("userId")).filter(|&id| id > 0),
    };

    let sys_prompt = s(config.get("systemPrompt")).trim().to_string();
    if !sys_prompt.is_empty() && prefix_messages.is_empty() {
        messages.push(json!({"role": "system", "content": sys_prompt}));
    }

    let model = if config.is_object() {
        s(config.get("model"))
    } else {
        String::new()
    };
    let initial_images_used: usize = messages
        .iter()
        .map(conv_message_builder::count_image_blocks)
        .sum();
    let prefix_attachment_chars: i64 = messages
        .iter()
        .map(|m| as_i64(m.get("_attachmentTextChars")).unwrap_or(0))
        .sum();

    let mut src: Vec<Value> = if exclude_last && !raw_messages.is_empty() {
        raw_messages[..raw_messages.len() - 1].to_vec()
    } else {
        raw_messages.to_vec()
    };

    if !exclude_last
        && src
            .last()
            .is_some_and(conv_message_builder::should_drop_trailing_empty_assistant)
    {
        src.pop();
    }

    let (deduped, _dropped_dups) = conv_message_builder::dedup_duplicate_user_messages(&src);
    let collapsed = conv_message_builder::collapse_historical_flow_sessions(&deduped);

    let mut attachment_count = 0usize;
    let mut has_attachments = false;
    let mut history_end: i64 = -1;
    let mut opening_human_index: Option<usize> = None;
    let mut latest_human_index: Option<usize> = None;

    for (idx, msg) in collapsed.iter().enumerate() {
        if let Some(atts) = msg.get("attachments").and_then(Value::as_array) {
            if !atts.is_empty() {
                has_attachments = true;
                attachment_count += atts.len();
            }
        }
        if truthy(msg.get("_isCompactionSummary")) {
            history_end = idx as i64;
        }
        if llm_fallback::is_request_message(msg) {
            if opening_human_index.is_none() {
                opening_human_index = Some(idx);
            }
            latest_human_index = Some(idx);
        }
    }

    let skip_flags: Vec<bool> = collapsed
        .iter()
        .map(conv_message_builder::should_skip_raw_message)
        .collect();

    json!({
        "initial_messages": messages,
        "retained_count": retained_count,
        "user_id": resolved_user_id,
        "model": model,
        "initial_images_used": initial_images_used,
        "prefix_attachment_chars": prefix_attachment_chars,
        "src": collapsed,
        "skip_flags": skip_flags,
        "has_attachments": has_attachments,
        "attachment_count": attachment_count,
        "history_end": history_end,
        "opening_human_index": opening_human_index,
        "latest_human_index": latest_human_index,
    })
}

pub fn finalize_user_message(payload: &Value) -> Value {
    let msg = payload.get("msg").unwrap_or(&Value::Null);
    let pdf_refs: Vec<String> = payload
        .get("pdf_refs")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    let canonical_refs: Option<Vec<String>> = payload
        .get("canonical_image_refs")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect());
    let video_budgets: Vec<usize> = payload
        .get("video_frame_budgets")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| as_usize(Some(v)).unwrap_or(0)).collect())
        .unwrap_or_default();
    let image_budget =
        payload
            .get("image_budget")
            .and_then(|v| if v.is_null() { None } else { as_usize(Some(v)) });
    let has_user_id = truthy(payload.get("user_id"));

    let (text_content, pdf_skipped) =
        conv_message_builder::format_user_text_content(msg, &pdf_refs);
    let authored_text = s(msg.get("content"));

    let images = msg
        .get("images")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_images = images
        .iter()
        .any(|img| img.is_object() && (truthy(img.get("base64")) || truthy(img.get("url"))));

    let videos = msg
        .get("videos")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_videos = videos
        .iter()
        .any(|v| v.is_object() && (truthy(v.get("frames")) || truthy(v.get("transcript"))));

    let attachments = msg
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_attachments = !attachments.is_empty();

    if !(has_images || has_videos || has_attachments) {
        let mut out = Map::new();
        out.insert("role".to_string(), Value::String("user".to_string()));
        out.insert("content".to_string(), Value::String(text_content.clone()));
        if text_content != authored_text {
            out.insert(
                "_authoredUserText".to_string(),
                Value::String(authored_text),
            );
        }
        return json!({
            "phase": "done",
            "message": Value::Object(out),
            "image_count": 0,
            "pdf_skipped": pdf_skipped,
            "sniff_warnings": [],
            "video_frames_added": 0,
        });
    }

    let (mut content_blocks, sniff_warnings) =
        conv_message_builder::build_image_content_blocks(images, canonical_refs.as_deref());

    let mut video_frames_added = 0usize;
    if has_videos {
        let own_images = content_blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("image_url"))
            .count();
        let remaining = image_budget.map(|b| b.saturating_sub(own_images));
        let (vblocks, added) =
            conv_message_builder::build_video_blocks(videos, &video_budgets, remaining);
        content_blocks.extend(vblocks);
        video_frames_added = added;
    }

    let attachment_blocks_provided = payload.get("attachment_blocks").and_then(Value::as_array);
    if has_attachments && has_user_id && attachment_blocks_provided.is_none() {
        let used = content_blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("image_url"))
            .count();
        let remaining = image_budget.map(|b| b.saturating_sub(used));
        return json!({
            "phase": "need_attachments",
            "content_blocks": content_blocks,
            "text_content": text_content,
            "authored_text": authored_text,
            "attachment_image_budget": remaining,
            "pdf_skipped": pdf_skipped,
            "sniff_warnings": sniff_warnings.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "video_frames_added": video_frames_added,
        });
    }

    if let Some(ab) = attachment_blocks_provided {
        content_blocks.extend(ab.iter().cloned());
    } else if has_attachments && !has_user_id {
        content_blocks.push(json!({
            "type": "text",
            "text": "[Attached media references require an owner-scoped live projection.]",
        }));
    }

    if !text_content.is_empty() {
        content_blocks.push(json!({"type": "text", "text": text_content}));
    }

    let image_count = content_blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("image_url"))
        .count();

    json!({
        "phase": "done",
        "message": {
            "role": "user",
            "content": content_blocks,
            "_authoredUserText": authored_text,
        },
        "image_count": image_count,
        "pdf_skipped": pdf_skipped,
        "sniff_warnings": sniff_warnings.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
        "video_frames_added": video_frames_added,
    })
}

pub fn prepare_and_assemble_assistant_messages(payload: &Value) -> Value {
    let msg = payload.get("msg").unwrap_or(&Value::Null);
    let replay_reasoning_model = truthy(payload.get("replay_reasoning_model"));
    let structured = payload.get("structured").filter(|v| v.is_array()).cloned();

    let rounds = msg
        .get("toolRounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_rounds = !rounds.is_empty();

    let mut final_content = msg
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if final_content.is_empty() {
        if let Some(segs) = msg.get("segments").and_then(Value::as_array) {
            if conv_message_builder::reviewed_silence_note(segs).is_some() {
                final_content = "[SILENT]".to_string();
            }
        }
    }

    let final_thinking = msg
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let replay_reasoning = !final_thinking.is_empty() && replay_reasoning_model;

    let responses_items: Vec<Value> = msg
        .get("_responsesItems")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|v| v.is_object()).cloned().collect())
        .unwrap_or_default();
    let anthropic_blocks: Vec<Value> = msg
        .get("_anthropicContentBlocks")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|v| v.is_object()).cloned().collect())
        .unwrap_or_default();
    let tool_summary = msg
        .get("toolSummary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let legacy_summary = if has_rounds && structured.is_none() && tool_summary.is_empty() {
        conv_message_builder::build_legacy_tool_summary_json(rounds)
    } else {
        String::new()
    };

    let assembled = pipeline_ops::assemble_assistant_messages(&json!({
        "has_rounds": has_rounds,
        "structured": structured,
        "final_content": final_content,
        "final_thinking": final_thinking,
        "replay_reasoning": replay_reasoning,
        "responses_items": responses_items,
        "anthropic_blocks": anthropic_blocks,
        "tool_summary": tool_summary,
        "legacy_summary": legacy_summary,
    }));

    let dropped_empty = truthy(assembled.get("dropped_empty"));
    if dropped_empty {
        return json!({
            "dropped_empty": true,
            "messages": [],
            "image_count": 0,
            "final_thinking_len": final_thinking.chars().count(),
        });
    }

    let turn_completed = msg.get("_turnStatus").and_then(Value::as_str) == Some("completed");
    let mut out_msgs: Vec<Value> = assembled
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut image_count = 0usize;
    for m in &mut out_msgs {
        if let Some(mobj) = m.as_object_mut() {
            preserve_source_into(msg, mobj);
            if turn_completed
                && mobj.get("role").and_then(Value::as_str) == Some("assistant")
                && (truthy(mobj.get("thinking_signature"))
                    || truthy(mobj.get("_anthropic_content_blocks")))
            {
                mobj.insert(
                    "_reasoning_continuity".to_string(),
                    Value::String("completed_turn".to_string()),
                );
            }
        }
        image_count += conv_message_builder::count_image_blocks(m);
    }

    json!({
        "dropped_empty": false,
        "messages": out_msgs,
        "image_count": image_count,
        "final_thinking_len": final_thinking.chars().count(),
    })
}

pub fn transform_message_batch(payload: &Value) -> Value {
    let retained_count = as_usize(payload.get("retained_count")).unwrap_or(0);
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let merged = if retained_count > 0 && retained_count <= messages.len() {
        let mut out = messages[..retained_count].to_vec();
        let suffix =
            conv_message_builder::merge_consecutive_same_role(messages[retained_count..].to_vec());
        out.extend(suffix);
        out
    } else {
        conv_message_builder::merge_consecutive_same_role(messages)
    };

    Value::Array(merged)
}

// ── 2. segments/_assemble.py ────────────────────────────────────────────────

pub fn release_continuation_prose(payload: &Value) -> Value {
    let mut entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let live_content = payload
        .get("live_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let live_thinking = payload
        .get("live_thinking")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rep_content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let rep_thinking = payload
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut released = false;
    for entry in &mut entries {
        let Some(eobj) = entry.as_object_mut() else {
            continue;
        };
        let mut drop_hold = false;
        if let Some(hold) = eobj.get_mut("liveTextHold").and_then(Value::as_object_mut) {
            let keys: Vec<String> = hold.keys().cloned().collect();
            for channel in keys {
                let end = as_usize(hold.get(&channel)).unwrap_or(0);
                let (live, rep) = if channel == "content" {
                    (live_content, rep_content)
                } else if channel == "thinking" {
                    (live_thinking, rep_thinking)
                } else {
                    ("", "")
                };
                let live_prefix: String = live.chars().take(end).collect();
                let rep_prefix: String = rep.chars().take(end).collect();
                if rep_prefix != live_prefix {
                    hold.remove(&channel);
                    released = true;
                }
            }
            if hold.is_empty() {
                drop_hold = true;
            }
        }
        if drop_hold {
            eobj.remove("liveTextHold");
        }
    }

    json!({
        "released": released,
        "entries": entries,
    })
}

pub fn assemble_rounds_and_tail(payload: &Value) -> Value {
    let rounds = payload
        .get("rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Value::Array(assemble_rounds_and_tail_with_rounds(rounds, payload, true))
}

/// Assemble the historical public blocks from borrowed, normalized round rows.
pub fn assemble_archived_rounds_and_tail(rounds: &[Value], content: &str, thinking: &str) -> Vec<Value> {
    let payload = json!({
        "term_content": content,
        "term_think": thinking,
        "live_round_statuses": segments::LIVE_ROUND_STATUSES,
    });
    assemble_rounds_and_tail_with_rounds(rounds, &payload, false)
}

fn assemble_rounds_and_tail_with_rounds(
    rounds: &[Value],
    payload: &Value,
    retain_source_positions: bool,
) -> Vec<Value> {
    let live_statuses: HashSet<String> = payload
        .get("live_round_statuses")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_else(|| {
            [
                "searching",
                "executing",
                "pending_approval",
                "awaiting_human",
                "awaiting_stdin",
            ]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect()
        });

    let ordered_batch_keys = if rounds.is_empty() {
        Vec::new()
    } else {
        segments::execution_batch_keys(rounds)
    };

    let mut segments_out: Vec<Value> = Vec::new();
    let mut previous_batch_key: Option<segments::BatchKey> = None;
    let mut trailing_first_tool_index: Option<usize> = None;
    let mut trailing_batch_live = false;
    let mut trailing_batch_prose = false;

    for (idx, r) in rounds.iter().enumerate() {
        if !r.is_object() || segments::is_synthetic_inbox_round(r) {
            continue;
        }
        let batch_key = ordered_batch_keys[idx].clone();
        let new_batch = previous_batch_key.as_ref() != Some(&batch_key);
        if new_batch {
            previous_batch_key = Some(batch_key.clone());
        }
        let occurrence = batch_key.occurrence;
        let (mut round_segs, batch_emitted_prose) =
            segments::build_round_segments(r, idx, occurrence, new_batch, false);
        if let Some(last_obj) = round_segs.last_mut().and_then(Value::as_object_mut) {
            if retain_source_positions && last_obj.get("type").and_then(Value::as_str) == Some("tool_use") {
                last_obj.insert("_sourceRoundIdx".to_string(), json!(idx));
            }
        }
        segments_out.extend(round_segs);
        if new_batch {
            trailing_first_tool_index = Some(segments_out.len() - 1);
            trailing_batch_live = false;
            trailing_batch_prose = batch_emitted_prose;
        }
        if r.get("status")
            .and_then(Value::as_str)
            .is_some_and(|st| live_statuses.contains(st))
        {
            trailing_batch_live = true;
        }
    }

    let continuation_records = payload
        .get("continuation_records")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let injected_notes = payload
        .get("injected_notes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let term_content = payload
        .get("term_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let term_think = payload
        .get("term_think")
        .and_then(Value::as_str)
        .unwrap_or("");
    let finish_reason = s(payload.get("finish_reason"));

    if !continuation_records.is_empty()
        || !injected_notes.is_empty()
        || !term_content.is_empty()
        || !term_think.is_empty()
    {
        let note_kinds: HashSet<String> = payload
            .get("note_kinds")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
            .unwrap_or_default();
        let note_actions: HashSet<String> = payload
            .get("note_actions")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
            .unwrap_or_default();
        let reason_limit = as_usize(payload.get("reason_limit")).unwrap_or(160);
        segments_out = segments::place_turn_tail(
            segments_out,
            continuation_records,
            injected_notes,
            term_content,
            term_think,
            &finish_reason,
            trailing_first_tool_index,
            trailing_batch_live,
            trailing_batch_prose,
            &note_kinds,
            &note_actions,
            reason_limit,
        );
    }

    segments_out
}

// ── 3. tool_display/_dispatch.py + _mcp.py + _context.py ────────────────────

pub fn resolve_display_family(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let project_enabled = truthy(payload.get("project_enabled"));
    let has_task = truthy(payload.get("has_task"));

    let is_code_exec = matches!(
        fn_name.as_str(),
        "run_command" | "check_background_command" | "kill_background_command"
    );
    let is_page_preview = fn_name == "browser_preview_page";

    let family = if !project_enabled && is_code_exec {
        "code_exec"
    } else if let Some(explicit_family) = payload
        .get("family_override")
        .and_then(Value::as_str)
        .filter(|f| !f.is_empty())
    {
        explicit_family
    } else {
        match fn_name.as_str() {
            "web_search" => "web_search",
            "search_knowledge" => "knowledge",
            "search_tools" => "tool_search",
            "execute" | "execute_tools" | "execute_program" => "execute",
            "fetch_url" => "fetch_url",
            "browser_download_url_to_server" | "download_url_to_server" => "server_download",
            "context_compact" => "compact",
            "read_tool_artifact" | "search_tool_artifact" => "artifact",
            "update_search_settings" => "search_settings",
            "ask_human" => "human_guidance",
            "todo_write" => "todo",
            "set_approval_delegate" => "swarm",
            "activate_skill"
            | "search_skills"
            | "load_skill"
            | "read_skill_resource"
            | "request_skill_install" => "skills",
            "paper_build"
            | "paper_layout"
            | "paper_import_arxiv"
            | "paper_cite_search"
            | "paper_cite_insert"
            | "paper_citation_audit"
            | "paper_check"
            | "paper_review"
            | "paper_scaffold"
            | "paper_propose_edits" => "paper_build",
            "poll" | "kill" => "scheduler",
            "inspect_image" => "inspect_image",
            "inspect_video" => "inspect_video",
            "await_device" => "desktop",
            _ if fn_name.starts_with("mcp__") => "mcp",
            _ if fn_name.starts_with("browser_") => "browser",
            _ if fn_name.starts_with("motion_video_") => "motion_video",
            _ if fn_name.starts_with("produce_")
                || matches!(
                    fn_name.as_str(),
                    "edit_slides"
                        | "patch_slides"
                        | "restyle_slides"
                        | "revert_slides"
                        | "edit_video"
                        | "revert_video"
                ) =>
            {
                "produce"
            }
            _ if fn_name.starts_with("local_serve_") => "local_serve",
            _ => "generic",
        }
    };

    let accepts_user_id = matches!(family, "mcp" | "generic" | "browser");
    let resolve_owner = has_task && accepts_user_id && !(family == "browser" && is_page_preview);
    let use_browser_scope = has_task && family == "browser" && !is_page_preview;

    json!({
        "family": family,
        "accepts_user_id": accepts_user_id,
        "resolve_owner": resolve_owner,
        "use_browser_scope": use_browser_scope,
    })
}

pub fn split_round_and_event_fields(payload: &Value) -> Value {
    let built = pipeline_ops::build_round_and_event_fields(payload);
    let round_entry = built
        .get("round_entry")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut ev_fields = built
        .get("event_fields")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut base_fields = Map::new();
    for key in [
        "roundNum",
        "query",
        "toolCallId",
        "toolArgs",
        "tStart",
        "attentionKind",
    ] {
        if let Some(v) = ev_fields.remove(key) {
            base_fields.insert(key.to_string(), v);
        }
    }

    json!({
        "round_entry": round_entry,
        "base_fields": Value::Object(base_fields),
        "extra_event_fields": Value::Object(ev_fields),
    })
}

pub fn extract_mcp_link_targets(payload: &Value) -> Value {
    let Some(fn_args_obj) = payload.get("fn_args").and_then(Value::as_object) else {
        return json!({"mode": "none", "links": {}});
    };
    let fn_args = Value::Object(fn_args_obj.clone());
    let fn_name = s(payload.get("fn_name"));
    let tool_content = payload.get("tool_content").filter(|v| !v.is_null());
    let evidence = payload.get("tool_result_evidence").filter(|v| !v.is_null());
    let policy = payload
        .get("policy")
        .filter(|v| v.is_object())
        .unwrap_or_else(|| default_llm_canvas_policy());

    let (label_opt, canvas_links) =
        tool_display::llm_canvas_display(&fn_name, &fn_args, tool_content, evidence, policy);
    if label_opt.is_some() {
        return json!({
            "mode": "llm_canvas",
            "links": canvas_links,
        });
    }

    let pid = fn_args_obj
        .get("project_id")
        .filter(|v| truthy(Some(v)))
        .map(|v| s(Some(v)).trim().to_string())
        .filter(|st| !st.is_empty());
    let pid_is_hex24 = pid
        .as_deref()
        .is_some_and(|st| st.len() == 24 && st.bytes().all(|b| b.is_ascii_hexdigit()));
    let doc_val = fn_args_obj.get("doc").filter(|v| truthy(Some(v)));
    let doc_cid = doc_val.map(tool_display::doc_cid).filter(|c| !c.is_empty());

    let project_name = payload.get("project_name").and_then(Value::as_str);
    let doc_title = payload.get("doc_title").and_then(Value::as_str);

    let project_label = pid.as_ref().map(|p| {
        tool_display::render_mcp_arg("project_id", &Value::String(p.clone()), project_name, None)
    });
    let doc_label = doc_val.map(|dv| tool_display::render_mcp_arg("doc", dv, None, doc_title));

    json!({
        "mode": "resolve",
        "project_id": pid,
        "project_id_is_hex24": pid_is_hex24,
        "project_label": project_label,
        "doc_cid": doc_cid,
        "doc_label": doc_label,
    })
}

const TAB_LABEL_TOOLS: &[&str] = &[
    "browser_read_page",
    "browser_devtools",
    "browser_execute_js",
    "browser_screenshot",
    "browser_navigate",
    "browser_click",
    "browser_type",
    "browser_press_key",
    "browser_menu_click",
    "browser_fill_form",
    "browser_close_tab",
    "browser_check",
    "browser_select_option",
];

pub fn plan_arg_enrichment(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let Some(fn_args_obj) = payload.get("fn_args").and_then(Value::as_object) else {
        return json!({"kind": "none"});
    };
    let owner_raw = s(payload.get("owner")).trim().to_string();
    let owner_valid = !owner_raw.is_empty()
        && owner_raw.bytes().all(|b| b.is_ascii_digit())
        && owner_raw.parse::<u64>().is_ok_and(|n| n >= 1);
    if !owner_valid {
        return json!({"kind": "none"});
    }

    let conv_key = match fn_name.as_str() {
        "get_conversation" => Some("conversation_id"),
        "project_peer_status" => Some("conv_id"),
        "project_message" | "project_intervene" => Some("to_conv_id"),
        _ => None,
    };
    if let Some(ck) = conv_key {
        let conv_ref = s(fn_args_obj.get(ck)).trim().to_string();
        if conv_ref.is_empty() {
            return json!({"kind": "none"});
        }
        return json!({
            "kind": "conv_title",
            "owner": owner_raw,
            "conv_ref": conv_ref,
        });
    }

    if TAB_LABEL_TOOLS.contains(&fn_name.as_str()) {
        let cfg = payload.get("cfg").unwrap_or(&Value::Null);
        let selected = s(cfg.get("browserClientId")).trim().to_string();
        let work_key = s(cfg.get("browserWorkKey")).trim().to_string();
        let tab_id = fn_args_obj
            .get("tab_id")
            .or_else(|| fn_args_obj.get("tabId"))
            .cloned()
            .unwrap_or(Value::Null);
        return json!({
            "kind": "tab_title",
            "owner": owner_raw,
            "selected_client_id": selected,
            "work_key": work_key,
            "tab_id": tab_id,
        });
    }

    if matches!(fn_name.as_str(), "poll" | "kill") {
        let fn_args = Value::Object(fn_args_obj.clone());
        let ids = tool_display::handle_ids(&fn_args);
        let bg_ids: Vec<String> = ids
            .into_iter()
            .filter(|id| id.starts_with("bg_") && id.len() > 3)
            .collect();
        if bg_ids.is_empty() {
            return json!({"kind": "none"});
        }
        return json!({
            "kind": "handle_labels",
            "owner": owner_raw,
            "owner_int": owner_raw.parse::<i64>().ok(),
            "bg_handle_ids": bg_ids,
        });
    }

    json!({"kind": "none"})
}

// ── 4. executor/_execute.py + _effects.py + _file_recovery.py ───────────────

pub fn build_executor_refusal_spec(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    let fn_name = s(payload.get("fn_name"));
    match kind.as_str() {
        "takeover_required" => json!({
            "code": "tool_effect_takeover_required",
            "retryable": false,
            "message": "This new write has no exact human decision covering the unresolved earlier operation.",
            "next_action": "Use the ordinary attended approval path; do not repeat this write automatically.",
            "rejection_meta": {"kind": "effect_recovery_required", "tool": fn_name},
        }),
        "tool_unavailable" => json!({
            "code": "tool_unavailable",
            "retryable": false,
            "message": format!(
                "Error: unknown tool \"{fn_name}\". This tool is not registered in the current execution scope and was not executed."
            ),
            "next_action": "Check the current available tool list and select a registered tool. Continue independent authorized work.",
        }),
        "tool_result_invalid" => json!({
            "code": "tool_result_invalid",
            "retryable": false,
            "message": s(payload.get("message")),
            "next_action": "Use another available tool to verify the outcome. Repair the handler receipt before retrying this tool; independent authorized work can continue.",
        }),
        _ => json!({}),
    }
}

pub fn plan_handler_error_outcome(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let exc_type = s(payload.get("exc_type"));
    let error_detail = s(payload.get("error_detail"));
    let arg_preview = s(payload.get("arg_preview"));
    let terminal_status = {
        let ts = s(payload.get("terminal_status"));
        if ts.is_empty() {
            "error".to_string()
        } else {
            ts
        }
    };
    let stopped_by = s(payload.get("stopped_by"));
    let is_unknown_workspace_root = truthy(payload.get("is_unknown_workspace_root"));
    let is_value_error = truthy(payload.get("is_value_error"));
    let is_invalid_handler_result = truthy(payload.get("is_invalid_handler_result"));

    let log_kind = if terminal_status == "aborted" {
        "aborted"
    } else if is_unknown_workspace_root {
        "unknown_workspace_root"
    } else if is_value_error {
        "value_error"
    } else {
        "unexpected_error"
    };

    let err_msg = pipeline_ops::resolve_tool_error_message(
        &fn_name,
        &exc_type,
        &error_detail,
        &arg_preview,
        &terminal_status,
        &stopped_by,
    );

    let invalid_spec = if is_invalid_handler_result {
        json!({
            "code": "tool_result_invalid",
            "retryable": false,
            "next_action": "Use another available tool to verify the outcome. Repair the handler receipt before retrying this tool; independent authorized work can continue.",
            "message": err_msg,
        })
    } else {
        Value::Null
    };

    let round_query = s(payload.get("round_query"));
    let query_override = if !round_query.is_empty() {
        round_query
    } else {
        fn_name.clone()
    };

    json!({
        "log_kind": log_kind,
        "audit_detail": truncate_chars(&error_detail, 200),
        "err_msg": err_msg,
        "invalid_handler_spec": invalid_spec,
        "query_override": query_override,
        "terminal_status": terminal_status,
        "emit_audit": log_kind == "unexpected_error",
    })
}

pub fn build_tool_effect_event(payload: &Value) -> Value {
    let mode = s(payload.get("mode"));
    if mode == "finish" {
        let returned = truthy(payload.get("returned"));
        if let Some(effect) = payload.get("effect").and_then(Value::as_object) {
            if effect.get("state").and_then(Value::as_str) == Some("entered") {
                let mut updated = effect.clone();
                updated.insert(
                    "state".to_string(),
                    Value::String(if returned { "returned" } else { "unknown" }.to_string()),
                );
                return json!({"updated": true, "effect": Value::Object(updated)});
            }
        }
        return json!({"updated": false});
    }

    let is_conversation_attempt = truthy(payload.get("is_conversation_attempt"));
    let is_durable_child = truthy(payload.get("is_durable_child"));
    let scope = if is_conversation_attempt {
        "attempt"
    } else if is_durable_child {
        "invocation"
    } else {
        "process"
    };
    let policy = s(payload.get("policy"));
    let operation_id = s(payload.get("operation_id"));
    let rn = as_i64(payload.get("round_num")).unwrap_or(0);
    let name = s(payload.get("tool_name"));
    let call_id = s(payload.get("call_id"));

    let effect = json!({
        "operationId": operation_id,
        "state": "entered",
        "recovery": policy,
        "scope": scope,
    });
    let needs_durable_ack = scope != "process" && policy != "read_only";
    let event_fields = if needs_durable_ack {
        json!({
            "roundNum": rn,
            "toolName": name,
            "toolCallId": call_id,
            "executionEffect": effect,
        })
    } else {
        Value::Null
    };

    json!({
        "scope": scope,
        "effect": effect,
        "needs_durable_ack": needs_durable_ack,
        "event_fields": event_fields,
    })
}

pub fn build_effect_reconciliation_payload(payload: &Value) -> RpcResult<Value> {
    let effect = payload
        .get("effect")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let scope = effect.get("scope").and_then(Value::as_str).unwrap_or("");
    if scope != "attempt" && scope != "invocation" {
        return Ok(json!({"skip": true}));
    }
    if effect.get("state").and_then(Value::as_str) != Some("entered")
        || effect.get("reconciliation").is_some_and(|v| !v.is_null())
    {
        return Err(RpcError::runtime_error(
            "Tool occurrence cannot bind another publication",
        ));
    }

    let child = scope == "invocation";
    let inspection_schema = if child {
        "InvocationToolEffectInspectionReference"
    } else {
        "ToolEffectInspectionReference"
    };
    let id_field = if child { "invocationId" } else { "turnId" };
    let id_value = if child {
        payload.get("task_id").cloned().unwrap_or(Value::Null)
    } else {
        payload.get("turn_id").cloned().unwrap_or(Value::Null)
    };
    let mut inspection_input = Map::new();
    inspection_input.insert(
        "conversationId".to_string(),
        payload
            .get("conversation_id")
            .cloned()
            .unwrap_or(Value::Null),
    );
    inspection_input.insert(id_field.to_string(), id_value);
    inspection_input.insert(
        "operationId".to_string(),
        effect.get("operationId").cloned().unwrap_or(Value::Null),
    );
    inspection_input.insert(
        "ownerScope".to_string(),
        payload.get("owner_scope").cloned().unwrap_or(Value::Null),
    );

    let inspection_key = if child {
        "invocationInspection"
    } else {
        "inspection"
    };

    let mut candidate = effect;
    if let Some(reference) = payload.get("decoded_reference").filter(|v| !v.is_null()) {
        candidate.insert("reconciliation".to_string(), reference.clone());
    }
    if let Some(insp) = payload.get("decoded_inspection").filter(|v| !v.is_null()) {
        candidate.insert(inspection_key.to_string(), insp.clone());
    }

    let candidate_val = Value::Object(candidate);
    Ok(json!({
        "skip": false,
        "is_child": child,
        "inspection_schema": inspection_schema,
        "inspection_key": inspection_key,
        "inspection_input": Value::Object(inspection_input),
        "candidate": candidate_val,
        "event_fields": {
            "roundNum": payload.get("round_num").cloned().unwrap_or(json!(0)),
            "toolName": s(payload.get("tool_name")),
            "toolCallId": s(payload.get("tool_call_id")),
            "executionEffect": candidate_val,
        },
    }))
}

fn recovery_key_tuple(reference: &Value) -> Value {
    let is_child = reference
        .as_object()
        .is_some_and(|o| o.contains_key("invocationId"));
    json!([
        reference
            .get("conversationId")
            .cloned()
            .unwrap_or(Value::Null),
        if is_child { "invocation" } else { "turn" },
        reference
            .get(if is_child { "invocationId" } else { "turnId" })
            .cloned()
            .unwrap_or(Value::Null),
        reference.get("operationId").cloned().unwrap_or(Value::Null),
    ])
}

fn recovery_fact_tuple(obs: &Value) -> Value {
    let is_child = obs
        .as_object()
        .is_some_and(|o| o.contains_key("invocationId"));
    json!([
        obs.get("conversationId").cloned().unwrap_or(Value::Null),
        if is_child { "invocation" } else { "turn" },
        obs.get(if is_child { "invocationId" } else { "turnId" })
            .cloned()
            .unwrap_or(Value::Null),
        obs.get("operationId").cloned().unwrap_or(Value::Null),
        obs.get("outcome").cloned().unwrap_or(Value::Null),
        obs.get("reason").cloned().unwrap_or(Value::Null),
    ])
}

fn inspection_arguments(reference: &Value) -> Value {
    let is_child = reference
        .as_object()
        .is_some_and(|o| o.contains_key("invocationId"));
    let mut m = Map::new();
    m.insert(
        "operation_id".to_string(),
        reference.get("operationId").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        if is_child { "invocation_id" } else { "turn_id" }.to_string(),
        reference
            .get(if is_child { "invocationId" } else { "turnId" })
            .cloned()
            .unwrap_or(Value::Null),
    );
    Value::Object(m)
}

pub fn fold_file_recovery_observations(payload: &Value) -> Value {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut latest: HashMap<String, (i64, Value, Value)> = HashMap::new();

    for item in items {
        let Some(iobj) = item.as_object() else {
            continue;
        };
        let number = as_i64(iobj.get("round")).unwrap_or(0);
        let obs = iobj.get("observation").unwrap_or(&Value::Null);
        let key_val = recovery_key_tuple(obs);
        let key_str = compact_json(&key_val);
        let fact = recovery_fact_tuple(obs);
        let replace = match latest.get(&key_str) {
            None => true,
            Some((prev_num, _, _)) => number >= *prev_num,
        };
        if replace {
            latest.insert(key_str, (number, key_val, fact));
        }
    }

    let entries: Vec<Value> = latest
        .into_values()
        .map(|(_, key_val, fact)| json!({"key": key_val, "fact": fact}))
        .collect();
    Value::Array(entries)
}

pub fn build_file_recovery_refusal_spec(payload: &Value) -> Value {
    let code = s(payload.get("code"));
    let mut message = s(payload.get("message"));
    let reference = payload.get("reference").filter(|v| v.is_object());

    let mut action =
        "Inspect the unresolved file operation before a new write; independent work may continue."
            .to_string();
    if let Some(ref_val) = reference {
        let args = inspection_arguments(ref_val);
        let exact = format!(
            "Call inspect_tool_effect({}). Replan before another write.",
            compact_json(&args)
        );
        if normalize_next_action(&exact) != exact {
            message.push_str(" Exact inspection: ");
            message.push_str(&exact);
            action = "Inspect the exact producing operation described in the error, then replan the new write.".to_string();
        } else {
            action = exact;
        }
    }

    json!({
        "code": code,
        "message": message,
        "retryable": false,
        "next_action": action,
    })
}

pub fn evaluate_file_recovery_inspection(payload: &Value) -> Value {
    let reference = payload.get("reference").cloned().unwrap_or(Value::Null);
    let observed = payload.get("observed").filter(|v| !v.is_null());
    let inspect_failed = truthy(payload.get("inspect_failed"));
    let current = payload.get("current").filter(|v| v.is_object());

    if observed.is_none() {
        return json!({
            "verdict": "refuse",
            "refusal_spec": build_file_recovery_refusal_spec(&json!({
                "code": "tool_effect_inspection_required",
                "message": "A prior write to this file is unresolved. Read its publication evidence before planning this new write.",
                "reference": reference,
            })),
        });
    }
    if inspect_failed || current.is_none() {
        return json!({
            "verdict": "refuse",
            "refusal_spec": build_file_recovery_refusal_spec(&json!({
                "code": "tool_effect_inspection_unavailable",
                "message": "The owning file service could not verify the prior operation; no new write started.",
                "reference": reference,
            })),
        });
    }

    let cur = current.unwrap();
    let cur_fact = recovery_fact_tuple(cur);
    if Some(&cur_fact) != observed {
        return json!({
            "verdict": "refuse",
            "refusal_spec": build_file_recovery_refusal_spec(&json!({
                "code": "tool_effect_inspection_changed",
                "message": "File-publication evidence changed after inspection. Read it again before planning a new write.",
                "reference": reference,
            })),
        });
    }
    if matches!(
        cur.get("reason").and_then(Value::as_str),
        Some("writer_active" | "evidence_unavailable")
    ) {
        return json!({
            "verdict": "refuse",
            "refusal_spec": build_file_recovery_refusal_spec(&json!({
                "code": "tool_effect_inspection_unavailable",
                "message": "The file writer is active or its evidence is unavailable. Wait for it to settle, then inspect again.",
                "reference": reference,
            })),
        });
    }
    if cur.get("outcome").and_then(Value::as_str) == Some("unknown") {
        return json!({
            "verdict": "unknown",
            "fact": cur_fact,
        });
    }

    json!({"verdict": "ok"})
}

// ── 5. commit_round/_commit.py + _derive.py ─────────────────────────────────

pub fn build_round_committed_event(payload: &Value) -> Value {
    let mode = s(payload.get("mode"));
    let task_id = s(payload.get("task_id"));
    let own_files = payload
        .get("modified_file_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let modified_files = payload.get("modified_files").cloned();
    let truncated = truthy(payload.get("modified_files_truncated"));
    let linear_checkpoint = payload
        .get("linear_git_checkpoint")
        .filter(|v| truthy(Some(v)));
    let workspace_delivery = payload.get("workspace_delivery").filter(|v| !v.is_null());

    let mut linear_fields = Map::new();
    if let Some(lc) = linear_checkpoint {
        linear_fields.insert("linearGitCheckpoint".to_string(), lc.clone());
    }
    if let Some(wd) = workspace_delivery {
        linear_fields.insert("workspaceDelivery".to_string(), wd.clone());
    }

    match mode.as_str() {
        "fh_disabled" => {
            if !own_files.is_empty() {
                let mut fields = linear_fields;
                fields.insert("taskId".to_string(), Value::String(task_id));
                fields.insert("modifiedFileList".to_string(), Value::Array(own_files));
                fields.insert(
                    "modifiedFiles".to_string(),
                    modified_files.unwrap_or(Value::Null),
                );
                fields.insert("modifiedFilesTruncated".to_string(), Value::Bool(truncated));
                return json!({
                    "emit": true,
                    "patch_projection": true,
                    "event_fields": Value::Object(fields),
                });
            }
            if !linear_fields.is_empty() {
                let mut fields = linear_fields;
                fields.insert("taskId".to_string(), Value::String(task_id));
                return json!({
                    "emit": true,
                    "patch_projection": false,
                    "event_fields": Value::Object(fields),
                });
            }
            json!({"emit": false, "patch_projection": false})
        }
        "no_snapshot" => {
            if own_files.is_empty() && linear_fields.is_empty() {
                return json!({"emit": false, "patch_projection": false});
            }
            let mut fields = linear_fields;
            fields.insert("taskId".to_string(), Value::String(task_id));
            fields.insert(
                "modifiedFileList".to_string(),
                if own_files.is_empty() {
                    Value::Null
                } else {
                    Value::Array(own_files.clone())
                },
            );
            fields.insert(
                "modifiedFiles".to_string(),
                if own_files.is_empty() {
                    Value::Null
                } else {
                    modified_files.unwrap_or(Value::Null)
                },
            );
            fields.insert("modifiedFilesTruncated".to_string(), Value::Bool(truncated));
            json!({
                "emit": true,
                "patch_projection": true,
                "event_fields": Value::Object(fields),
            })
        }
        _ => {
            // "snapshot_amend"
            let snap_id = s(payload.get("snapshot_id"));
            let mut fields = linear_fields;
            fields.insert("snapshotId".to_string(), Value::String(snap_id.clone()));
            fields.insert("gitSha".to_string(), Value::String(snap_id));
            fields.insert("taskId".to_string(), Value::String(task_id));
            if !own_files.is_empty() {
                fields.insert("modifiedFileList".to_string(), Value::Array(own_files));
                fields.insert(
                    "modifiedFiles".to_string(),
                    modified_files.unwrap_or(Value::Null),
                );
                fields.insert("modifiedFilesTruncated".to_string(), Value::Bool(truncated));
            }
            json!({
                "emit": true,
                "patch_projection": true,
                "event_fields": Value::Object(fields),
            })
        }
    }
}

pub fn merge_external_file_entries(payload: &Value) -> Value {
    let existing = payload
        .get("existing")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let kind = s(payload.get("kind"));

    let binding: Map<String, Value> =
        if let Some(explicit) = payload.get("binding").and_then(Value::as_object) {
            explicit.clone()
        } else if kind == "remote" {
            let root = s(payload.get("root"));
            let agent_id = s(payload.get("agent_id"));
            let mut m = Map::new();
            m.insert("source".to_string(), Value::String("local".to_string()));
            m.insert("root".to_string(), Value::String(root.clone()));
            m.insert(
                "rootPath".to_string(),
                Value::String(format!("remote:{agent_id}:{root}")),
            );
            m
        } else {
            // "overleaf"
            let mut m = Map::new();
            m.insert("source".to_string(), Value::String("overleaf".to_string()));
            m.insert(
                "mcpServer".to_string(),
                Value::String(s(payload.get("server"))),
            );
            m.insert(
                "projectId".to_string(),
                payload.get("project_id").cloned().unwrap_or(Value::Null),
            );
            m
        };

    let mut merged = existing;
    for entry in entries {
        let mut combined = entry.as_object().cloned().unwrap_or_default();
        for (k, v) in &binding {
            combined.insert(k.clone(), v.clone());
        }
        merged = commit_round::merge_live_file_entry(&merged, &Value::Object(combined));
    }

    Value::Array(merged)
}

// ── RPC entry points ────────────────────────────────────────────────────────

pub fn rpc_prepare_transform_plan(payload: &Value) -> RpcResult<Value> {
    Ok(prepare_transform_plan(payload))
}
pub fn rpc_finalize_user_message(payload: &Value) -> RpcResult<Value> {
    Ok(finalize_user_message(payload))
}
pub fn rpc_prepare_and_assemble_assistant_messages(payload: &Value) -> RpcResult<Value> {
    Ok(prepare_and_assemble_assistant_messages(payload))
}
pub fn rpc_transform_message_batch(payload: &Value) -> RpcResult<Value> {
    Ok(transform_message_batch(payload))
}
pub fn rpc_release_continuation_prose(payload: &Value) -> RpcResult<Value> {
    Ok(release_continuation_prose(payload))
}
pub fn rpc_assemble_rounds_and_tail(payload: &Value) -> RpcResult<Value> {
    Ok(assemble_rounds_and_tail(payload))
}
pub fn rpc_resolve_display_family(payload: &Value) -> RpcResult<Value> {
    Ok(resolve_display_family(payload))
}
pub fn rpc_split_round_and_event_fields(payload: &Value) -> RpcResult<Value> {
    Ok(split_round_and_event_fields(payload))
}
pub fn rpc_extract_mcp_link_targets(payload: &Value) -> RpcResult<Value> {
    Ok(extract_mcp_link_targets(payload))
}
pub fn rpc_plan_arg_enrichment(payload: &Value) -> RpcResult<Value> {
    Ok(plan_arg_enrichment(payload))
}
pub fn rpc_build_executor_refusal_spec(payload: &Value) -> RpcResult<Value> {
    Ok(build_executor_refusal_spec(payload))
}
pub fn rpc_plan_handler_error_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(plan_handler_error_outcome(payload))
}
pub fn rpc_build_tool_effect_event(payload: &Value) -> RpcResult<Value> {
    Ok(build_tool_effect_event(payload))
}
pub fn rpc_build_effect_reconciliation_payload(payload: &Value) -> RpcResult<Value> {
    build_effect_reconciliation_payload(payload)
}
pub fn rpc_fold_file_recovery_observations(payload: &Value) -> RpcResult<Value> {
    Ok(fold_file_recovery_observations(payload))
}
pub fn rpc_build_file_recovery_refusal_spec(payload: &Value) -> RpcResult<Value> {
    Ok(build_file_recovery_refusal_spec(payload))
}
pub fn rpc_evaluate_file_recovery_inspection(payload: &Value) -> RpcResult<Value> {
    Ok(evaluate_file_recovery_inspection(payload))
}
pub fn rpc_build_round_committed_event(payload: &Value) -> RpcResult<Value> {
    Ok(build_round_committed_event(payload))
}
pub fn rpc_merge_external_file_entries(payload: &Value) -> RpcResult<Value> {
    Ok(merge_external_file_entries(payload))
}
pub fn rpc_classify_live_stamp_miss(payload: &Value) -> RpcResult<Value> {
    let terminal: Vec<String> = payload
        .get("terminal_statuses")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    Ok(commit_round::classify_live_stamp_miss(
        payload.get("probe").filter(|v| !v.is_null()),
        &terminal,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conv_message_builder_transform_ops() {
        let plan = prepare_transform_plan(&json!({
            "raw_messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "ok"},
                {"role": "assistant", "content": ""},
            ],
            "config": {"systemPrompt": "Be concise", "userId": 7, "model": "m1"},
            "exclude_last": false,
        }));
        assert_eq!(plan["user_id"], 7);
        assert_eq!(plan["initial_messages"].as_array().unwrap().len(), 1);
        // Trailing empty assistant dropped
        assert_eq!(plan["src"].as_array().unwrap().len(), 2);

        let usr = finalize_user_message(&json!({
            "msg": {"role": "user", "content": "hello", "attachments": [{"id": "a1"}]},
            "user_id": null,
        }));
        assert_eq!(usr["phase"], "done");
        assert!(usr["message"]["content"].is_array());

        let asst = prepare_and_assemble_assistant_messages(&json!({
            "msg": {
                "role": "assistant",
                "content": "answer",
                "_turnStatus": "completed",
                "_turnId": "t1",
                "_anthropicContentBlocks": [{"type": "thinking", "thinking": "x"}],
            },
            "replay_reasoning_model": false,
        }));
        assert_eq!(asst["dropped_empty"], false);
        assert_eq!(
            asst["messages"][0]["_reasoning_continuity"],
            "completed_turn"
        );
        assert_eq!(asst["messages"][0]["_turnId"], "t1");
    }

    #[test]
    fn segments_and_tool_display_ops() {
        let rel = release_continuation_prose(&json!({
            "entries": [{"liveTextHold": {"content": 5}}],
            "live_content": "hello world",
            "content": "different",
        }));
        assert_eq!(rel["released"], true);
        assert!(rel["entries"][0].get("liveTextHold").is_none());

        let segs = assemble_rounds_and_tail(&json!({
            "rounds": [{"roundNum": 1, "toolName": "read_files", "status": "done", "llmRound": 0}],
            "term_content": "Final answer",
        }));
        let arr = segs.as_array().unwrap();
        assert_eq!(arr[0]["type"], "tool_use");
        assert_eq!(arr[0]["_sourceRoundIdx"], 0);
        assert_eq!(arr[1]["type"], "text");
        assert_eq!(arr[1]["text"], "Final answer");

        let fam = resolve_display_family(&json!({
            "fn_name": "run_command",
            "project_enabled": false,
            "has_task": true,
        }));
        assert_eq!(fam["family"], "code_exec");

        let links = extract_mcp_link_targets(&json!({
            "fn_name": "mcp__overleaf__read",
            "fn_args": {"project_id": "507f1f77bcf86cd799439011"},
            "project_name": "Paper",
        }));
        assert_eq!(links["mode"], "resolve");
        assert_eq!(links["project_id_is_hex24"], true);
        assert_eq!(links["project_label"], "Paper");

        let enrich = plan_arg_enrichment(&json!({
            "fn_name": "poll",
            "fn_args": {"ids": ["bg_abc123", "agent_1"]},
            "owner": "42",
        }));
        assert_eq!(enrich["kind"], "handle_labels");
        assert_eq!(enrich["bg_handle_ids"], json!(["bg_abc123"]));
    }

    #[test]
    fn executor_and_commit_round_ops() {
        let eff = build_tool_effect_event(&json!({
            "is_conversation_attempt": true,
            "policy": "reconcile",
            "operation_id": "op1",
            "round_num": 1,
            "tool_name": "write_file",
            "call_id": "tc1",
        }));
        assert_eq!(eff["scope"], "attempt");
        assert_eq!(eff["needs_durable_ack"], true);

        let rec = build_effect_reconciliation_payload(&json!({
            "effect": {"operationId": "op1", "state": "entered", "scope": "attempt"},
            "conversation_id": "c1",
            "turn_id": "t1",
            "owner_scope": "u1:c1",
            "round_num": 1,
            "tool_name": "write_file",
            "tool_call_id": "tc1",
        }))
        .unwrap();
        assert_eq!(rec["skip"], false);
        assert_eq!(rec["inspection_schema"], "ToolEffectInspectionReference");

        let insp = evaluate_file_recovery_inspection(&json!({
            "reference": {"conversationId": "c1", "turnId": "t1", "operationId": "op1"},
            "observed": null,
        }));
        assert_eq!(insp["verdict"], "refuse");
        assert_eq!(
            insp["refusal_spec"]["code"],
            "tool_effect_inspection_required"
        );

        let merged = merge_external_file_entries(&json!({
            "kind": "remote",
            "agent_id": "ag1",
            "root": "repo",
            "existing": [],
            "entries": [{"path": "a.py", "action": "modified", "changeId": "ch1"}],
        }));
        assert_eq!(merged[0]["rootPath"], "remote:ag1:repo");
    }
}
