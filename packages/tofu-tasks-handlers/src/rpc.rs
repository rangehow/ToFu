//! Unified RPC dispatcher for `tofu-tasks-handlers-cli` across all 9 `tasks_pkg` domains.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::commit_round;
use crate::conv_message_builder;
use crate::error::{RpcError, RpcResult};
use crate::executor;
use crate::handlers::{
    artifacts, gates, gateway, gateway_project, presenters, produce, search_ops,
};
use crate::llm_fallback;
use crate::manager;
use crate::manager_ops;
use crate::pipeline_ops;
use crate::segments::{self, BaseBatchKey, LlmRoundId};
use crate::stream_handler;
use crate::tool_display;

/// Per-daemon state for the persistent JSONL process.
#[derive(Default)]
pub struct RpcState {
    pub requests_served: u64,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

fn as_slice<'a>(payload: &'a Value, key: &str) -> &'a [Value] {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn as_str<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn as_opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn as_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn as_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn as_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn as_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn as_string_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn as_string_set(payload: &Value, key: &str) -> HashSet<String> {
    as_string_vec(payload, key).into_iter().collect()
}

fn parse_llm_round_id(v: Option<&Value>) -> RpcResult<LlmRoundId> {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .map(LlmRoundId::Int)
            .ok_or_else(|| RpcError::value_error("llm_round must be integer or string")),
        Some(Value::String(s)) => Ok(LlmRoundId::Str(s.clone())),
        _ => Err(RpcError::value_error("llm_round must be integer or string")),
    }
}

/// Dispatch one RPC operation across all 9 domains.
pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    state.requests_served += 1;
    match op {
        "version" => Ok(json!({
            "crate": "tofu-tasks-handlers",
            "version": env!("CARGO_PKG_VERSION"),
            "requests_served": state.requests_served,
            "domains": [
                "segments",
                "conv_message_builder",
                "commit_round",
                "tool_display",
                "stream_handler",
                "llm_fallback",
                "executor",
                "manager",
                "handlers",
            ],
        })),

        // ------------------------------------------------------------------
        // 1. segments
        // ------------------------------------------------------------------
        "segments.is_synthetic_inbox_round" => {
            let round = payload.get("round").unwrap_or(&Value::Null);
            Ok(Value::Bool(segments::is_synthetic_inbox_round(round)))
        }
        "segments.execution_llm_round" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(match segments::execution_llm_round(value) {
                Some(id) => id.to_value(),
                None => Value::Null,
            })
        }
        "segments.execution_identity" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let (attempt_id, task_id) = segments::execution_identity(value);
            Ok(json!([attempt_id, task_id]))
        }
        "segments.execution_batch_keys" => {
            let values = as_slice(payload, "values");
            let keys = segments::execution_batch_keys(values);
            let encoded: Vec<Value> = keys
                .into_iter()
                .map(|k| match k.base {
                    BaseBatchKey::Llm(scope, round_id) => {
                        json!(["llm", scope, round_id.to_value(), k.occurrence])
                    }
                    BaseBatchKey::Position(scope, pos) => {
                        json!(["position", scope, pos, k.occurrence])
                    }
                })
                .collect();
            Ok(Value::Array(encoded))
        }
        "segments.model_batch_block_suffix" => {
            let lr = parse_llm_round_id(payload.get("llm_round"))?;
            let attempt_id = as_str(payload, "attempt_id");
            let task_id = as_str(payload, "task_id");
            Ok(Value::String(segments::model_batch_block_suffix(
                &lr, attempt_id, task_id,
            )))
        }
        "segments.round_block_suffix" => {
            let round_dict = payload.get("round_dict").unwrap_or(&Value::Null);
            let position = as_usize(payload, "position", 0);
            Ok(Value::String(segments::round_block_suffix(
                round_dict, position,
            )))
        }
        "segments.tool_block_id" => {
            let round_dict = payload.get("round_dict").unwrap_or(&Value::Null);
            let position = as_usize(payload, "position", 0);
            Ok(Value::String(segments::tool_block_id(round_dict, position)))
        }
        "segments.is_superseded_provider_attempt_round" => {
            let round_dict = payload.get("round_dict").unwrap_or(&Value::Null);
            Ok(Value::Bool(segments::is_superseded_provider_attempt_round(
                round_dict,
            )))
        }
        "segments.tool_use_segment_from_round" => {
            let round_dict = payload.get("round_dict").unwrap_or(&Value::Null);
            let position = as_usize(payload, "position", 0);
            let include_round = as_bool(payload, "include_round", false);
            Ok(segments::tool_use_segment_from_round(
                round_dict,
                position,
                include_round,
            ))
        }
        "segments.to_json" => {
            let segs = as_slice(payload, "segments");
            Ok(Value::Array(segments::segments_to_json(segs)))
        }
        "segments.round_compatible" => {
            let seg = payload.get("segment").unwrap_or(&Value::Null);
            let round_entry = payload.get("round_entry").unwrap_or(&Value::Null);
            Ok(Value::Bool(segments::segment_round_compatible(
                seg,
                round_entry,
            )))
        }
        "segments.rehydrate" => {
            let thin_segments = as_slice(payload, "thin_segments");
            let tool_rounds = as_slice(payload, "tool_rounds");
            let (segs, matched) = segments::rehydrate_segments(thin_segments, tool_rounds);
            Ok(json!({"segments": segs, "matched": matched}))
        }
        "segments.derive_content" => {
            let segs = as_slice(payload, "segments");
            Ok(Value::String(segments::derive_content(segs)))
        }
        "segments.derive_thinking" => {
            let segs = as_slice(payload, "segments");
            Ok(Value::String(segments::derive_thinking(segs)))
        }
        "segments.derive_tool_rounds" => {
            let segs = as_slice(payload, "segments");
            Ok(Value::Array(segments::derive_tool_rounds(segs)))
        }
        "segments.rounds_view" => {
            let segs = as_slice(payload, "segments");
            Ok(Value::Array(segments::rounds_view_from_segments(segs)))
        }
        "segments.apply_edited_deliverable" => {
            let segs = as_slice(payload, "segments");
            let new_content = as_str(payload, "new_content");
            Ok(
                match segments::apply_edited_deliverable(segs, new_content) {
                    Some(updated) => Value::Array(updated),
                    None => Value::Null,
                },
            )
        }
        "segments.insert_continuation_prose" => {
            let mut segs = as_slice(payload, "segments").to_vec();
            let records = as_slice(payload, "records");
            segments::insert_continuation_prose_segments(&mut segs, records);
            Ok(Value::Array(segs))
        }
        "segments.merge_injected_notes" => {
            let segs = as_slice(payload, "segments").to_vec();
            let notes = as_slice(payload, "notes");
            let note_kinds = as_string_set(payload, "note_kinds");
            let note_actions = as_string_set(payload, "note_actions");
            let reason_limit = as_usize(payload, "reason_limit", 120);
            Ok(Value::Array(segments::merge_injected_note_segments(
                segs,
                notes,
                &note_kinds,
                &note_actions,
                reason_limit,
            )))
        }
        "segments.build_round_segments" => {
            let round_dict = payload.get("round_dict").unwrap_or(&Value::Null);
            let idx = as_usize(payload, "idx", 0);
            let occurrence = as_usize(payload, "occurrence", 0);
            let new_batch = as_bool(payload, "new_batch", true);
            let include_round = as_bool(payload, "include_round", false);
            let (segs, has_prose) = segments::build_round_segments(
                round_dict,
                idx,
                occurrence,
                new_batch,
                include_round,
            );
            Ok(json!({"segments": segs, "has_prose": has_prose}))
        }
        "segments.place_turn_tail" => {
            let segs = as_slice(payload, "segments").to_vec();
            let continuation_records = as_slice(payload, "continuation_records");
            let injected_notes = as_slice(payload, "injected_notes");
            let term_content = as_str(payload, "term_content");
            let term_think = as_str(payload, "term_think");
            let finish_reason = as_str(payload, "finish_reason");
            let trailing_first_tool_index = payload
                .get("trailing_first_tool_index")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let trailing_batch_live = as_bool(payload, "trailing_batch_live", false);
            let trailing_batch_prose = as_bool(payload, "trailing_batch_prose", false);
            let note_kinds = as_string_set(payload, "note_kinds");
            let note_actions = as_string_set(payload, "note_actions");
            let reason_limit = as_usize(payload, "reason_limit", 120);
            Ok(Value::Array(segments::place_turn_tail(
                segs,
                continuation_records,
                injected_notes,
                term_content,
                term_think,
                finish_reason,
                trailing_first_tool_index,
                trailing_batch_live,
                trailing_batch_prose,
                &note_kinds,
                &note_actions,
                reason_limit,
            )))
        }

        // ------------------------------------------------------------------
        // 2. conv_message_builder
        // ------------------------------------------------------------------
        "conv_message_builder.same_source_boundary" => {
            let left = payload.get("left").unwrap_or(&Value::Null);
            let right = payload.get("right").unwrap_or(&Value::Null);
            Ok(Value::Bool(conv_message_builder::same_source_boundary(
                left, right,
            )))
        }
        "conv_message_builder.same_logical_user_turn" => {
            let left = payload.get("left").unwrap_or(&Value::Null);
            let right = payload.get("right").unwrap_or(&Value::Null);
            Ok(Value::Bool(conv_message_builder::same_logical_user_turn(
                left, right,
            )))
        }
        "conv_message_builder.dedup_duplicate_user_messages" => {
            let src = as_slice(payload, "messages");
            let (deduped, dropped) = conv_message_builder::dedup_duplicate_user_messages(src);
            Ok(json!({"messages": deduped, "dropped": dropped}))
        }
        "conv_message_builder.collapse_historical_flow_sessions" => {
            let src = as_slice(payload, "messages");
            Ok(Value::Array(
                conv_message_builder::collapse_historical_flow_sessions(src),
            ))
        }
        "conv_message_builder.merge_consecutive_same_role" => {
            let messages = as_slice(payload, "messages").to_vec();
            Ok(Value::Array(
                conv_message_builder::merge_consecutive_same_role(messages),
            ))
        }
        "conv_message_builder.build_assistant_tool_call_message" => {
            let tool_calls = payload
                .get("tool_calls")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let content = as_opt_str(payload, "content");
            let reasoning_content = as_opt_str(payload, "reasoning_content");
            let thinking_signature = as_opt_str(payload, "thinking_signature");
            let responses_items = payload
                .get("responses_items")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let anthropic_content_blocks = payload
                .get("anthropic_content_blocks")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            Ok(conv_message_builder::build_assistant_tool_call_message(
                tool_calls,
                content,
                reasoning_content,
                thinking_signature,
                responses_items,
                anthropic_content_blocks,
            ))
        }
        "conv_message_builder.build_tool_call_messages_from_batches" => {
            let batches = as_slice(payload, "batches");
            Ok(Value::Array(
                conv_message_builder::build_tool_call_messages_from_batches(batches),
            ))
        }
        "conv_message_builder.count_image_blocks" => {
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            Ok(json!(conv_message_builder::count_image_blocks(msg)))
        }
        "conv_message_builder.sniff_image_mime" => {
            let b64 = as_str(payload, "data_b64");
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| RpcError::value_error(format!("invalid base64: {e}")))?;
            Ok(
                match conv_message_builder::sniff_image_mime_from_bytes(&bytes) {
                    Some(mime) => Value::String(mime.to_string()),
                    None => Value::Null,
                },
            )
        }
        "conv_message_builder.canonical_image_ref" => {
            let url = as_str(payload, "url");
            Ok(Value::String(conv_message_builder::canonical_image_ref(
                url,
            )))
        }
        "conv_message_builder.format_user_text_content" => {
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            let pdf_refs = as_string_vec(payload, "pdf_refs");
            let (text, skipped) = conv_message_builder::format_user_text_content(msg, &pdf_refs);
            Ok(json!({"text": text, "skipped": skipped}))
        }
        "conv_message_builder.build_image_content_blocks" => {
            let images = as_slice(payload, "images");
            let canonical_refs =
                payload
                    .get("canonical_refs")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|v| v.as_str().unwrap_or("").to_string())
                            .collect::<Vec<_>>()
                    });
            let (blocks, refs) =
                conv_message_builder::build_image_content_blocks(images, canonical_refs.as_deref());
            let refs_json: Vec<Value> = refs.into_iter().map(|(a, b)| json!([a, b])).collect();
            Ok(json!({"blocks": blocks, "refs": refs_json}))
        }
        "conv_message_builder.fmt_video_ts" => {
            let seconds = as_f64(payload, "seconds", 0.0);
            Ok(Value::String(conv_message_builder::fmt_video_ts(seconds)))
        }
        "conv_message_builder.thin_frames" => {
            let frames = as_slice(payload, "frames");
            let budget = as_usize(payload, "budget", 0);
            Ok(Value::Array(conv_message_builder::thin_frames(
                frames, budget,
            )))
        }
        "conv_message_builder.build_video_blocks" => {
            let videos = as_slice(payload, "videos");
            let per_video_budgets: Vec<usize> = payload
                .get("per_video_budgets")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| v.as_u64().unwrap_or(0) as usize)
                        .collect()
                })
                .unwrap_or_default();
            let image_budget = payload
                .get("image_budget")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let (blocks, remaining) =
                conv_message_builder::build_video_blocks(videos, &per_video_budgets, image_budget);
            Ok(json!({"blocks": blocks, "remaining_budget": remaining}))
        }
        "conv_message_builder.reviewed_silence_note" => {
            let segs = as_slice(payload, "segments");
            Ok(conv_message_builder::reviewed_silence_note(segs).unwrap_or(Value::Null))
        }
        "conv_message_builder.build_legacy_tool_summary_json" => {
            let rounds = as_slice(payload, "rounds");
            Ok(Value::String(
                conv_message_builder::build_legacy_tool_summary_json(rounds),
            ))
        }
        "conv_message_builder.should_drop_trailing_empty_assistant" => {
            let last = payload.get("last").unwrap_or(&Value::Null);
            Ok(Value::Bool(
                conv_message_builder::should_drop_trailing_empty_assistant(last),
            ))
        }
        "conv_message_builder.should_skip_raw_message" => {
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            Ok(Value::Bool(conv_message_builder::should_skip_raw_message(
                msg,
            )))
        }
        "conv_message_builder.value_to_py_str" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(conv_message_builder::value_to_py_str(value)))
        }

        // ------------------------------------------------------------------
        // 3. commit_round
        // ------------------------------------------------------------------
        "commit_round.collect_scan_roots" => {
            let project_path = as_opt_str(payload, "project_path");
            let project_paths: Vec<String> = payload
                .get("project_paths")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            let runtime_roots = as_string_vec(payload, "runtime_roots");
            let live_modified_files = as_slice(payload, "live_modified_files");
            let external_source = payload
                .get("all_live_modified_files")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(live_modified_files);
            let (scan_roots, configured_roots) = commit_round::collect_scan_roots(
                project_path,
                &project_paths,
                &runtime_roots,
                live_modified_files,
            );
            let external = commit_round::extract_external_file_entries(external_source);
            Ok(json!({
                "scan_roots": scan_roots,
                "configured_roots": configured_roots,
                "external": external,
            }))
        }
        "commit_round.filter_own_mods" => {
            let root_mods = as_slice(payload, "root_mods");
            let task_id = as_opt_str(payload, "task_id");
            let task_start = as_f64(payload, "task_start", 0.0);
            let is_configured_root = as_bool(payload, "is_configured_root", false);
            let recover_conversation_journal =
                as_bool(payload, "recover_conversation_journal", false);
            let has_conv_id = as_bool(payload, "has_conv_id", false);
            let (mods, recovered) = commit_round::filter_own_mods(
                root_mods,
                task_id,
                task_start,
                is_configured_root,
                recover_conversation_journal,
                has_conv_id,
            );
            Ok(json!({"mods": mods, "recovered_from_journal": recovered}))
        }
        "commit_round.file_change_identity_key" => {
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            let (a, b, c, d, e) = commit_round::file_change_identity_key(entry);
            Ok(json!([a, b, c, d, e]))
        }
        "commit_round.merge_live_file_entry" => {
            let files = as_slice(payload, "files");
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            Ok(Value::Array(commit_round::merge_live_file_entry(
                files, entry,
            )))
        }
        "commit_round.classify_turn_mods_to_file_list" => {
            let turn_mods = as_slice(payload, "turn_mods");
            let external = as_slice(payload, "external");
            let project_path = as_str(payload, "project_path");
            let mut existing_paths = HashMap::new();
            if let Some(obj) = payload.get("existing_paths").and_then(Value::as_object) {
                for (k, v) in obj {
                    existing_paths.insert(k.clone(), v.as_bool().unwrap_or(false));
                }
            }
            Ok(Value::Array(commit_round::classify_turn_mods_to_file_list(
                turn_mods,
                external,
                project_path,
                &existing_paths,
            )))
        }
        "commit_round.unified_diff_lines" => {
            let old_owned = as_string_vec(payload, "old_lines");
            let new_owned = as_string_vec(payload, "new_lines");
            let old_refs: Vec<&str> = old_owned.iter().map(String::as_str).collect();
            let new_refs: Vec<&str> = new_owned.iter().map(String::as_str).collect();
            let context = as_usize(payload, "context", 3);
            Ok(json!(commit_round::unified_diff_lines(
                &old_refs, &new_refs, context
            )))
        }
        "commit_round.build_turn_diff_markdown" => {
            let entries = as_slice(payload, "entries");
            let max_files = as_usize(payload, "max_files", 20);
            let max_file_chars = as_usize(payload, "max_file_chars", 4000);
            let max_diff_lines = as_usize(payload, "max_diff_lines", 120);
            let max_total_chars = as_usize(payload, "max_total_chars", 16000);
            Ok(commit_round::build_turn_diff_markdown(
                entries,
                max_files,
                max_file_chars,
                max_diff_lines,
                max_total_chars,
            ))
        }

        // ------------------------------------------------------------------
        // 4. tool_display
        // ------------------------------------------------------------------
        "tool_display.split_rootname_prefix" => {
            let path_str = as_str(payload, "path_str");
            let (head, rest) = tool_display::split_rootname_prefix(path_str);
            Ok(json!([head, rest]))
        }
        "tool_display.extract_first_path_arg" => {
            let fn_name = as_str(payload, "fn_name");
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            Ok(Value::String(tool_display::extract_first_path_arg(
                fn_name, fn_args,
            )))
        }
        "tool_display.resolve_tool_root_name" => {
            let fn_name = as_str(payload, "fn_name");
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let registry_items: Vec<(String, String)> = payload
                .get("registry_items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            let a = pair.first()?.as_str()?.to_string();
                            let b = pair.get(1)?.as_str()?.to_string();
                            Some((a, b))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let abs_raw_path = as_str(payload, "abs_raw_path");
            let abs_primary = as_str(payload, "abs_primary");
            Ok(Value::String(
                tool_display::resolve_tool_root_name_from_snapshot(
                    fn_name,
                    fn_args,
                    &registry_items,
                    abs_raw_path,
                    abs_primary,
                ),
            ))
        }
        "tool_display.handle_ids" => {
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            Ok(json!(tool_display::handle_ids(fn_args)))
        }
        "tool_display.one_line" => {
            let text = as_str(payload, "text");
            Ok(Value::String(tool_display::one_line(text)))
        }
        "tool_display.parse_namespaced_mcp_name" => {
            let fn_name = as_str(payload, "fn_name");
            Ok(match tool_display::parse_namespaced_mcp_name(fn_name) {
                Some((ns, tool)) => json!([ns, tool]),
                None => Value::Null,
            })
        }
        "tool_display.doc_cid" => {
            let val = payload.get("val").unwrap_or(&Value::Null);
            Ok(Value::String(tool_display::doc_cid(val)))
        }
        "tool_display.short_project_id" => {
            let pid = as_str(payload, "pid");
            let cached_name = as_opt_str(payload, "cached_name");
            Ok(Value::String(tool_display::short_project_id(
                pid,
                cached_name,
            )))
        }
        "tool_display.short_doc_id" => {
            let val = payload.get("val").unwrap_or(&Value::Null);
            let cached_title = as_opt_str(payload, "cached_title");
            Ok(Value::String(tool_display::short_doc_id(val, cached_title)))
        }
        "tool_display.short_job_id" => {
            let val = as_str(payload, "val");
            Ok(Value::String(tool_display::short_job_id(val)))
        }
        "tool_display.render_mcp_arg" => {
            let key = as_str(payload, "key");
            let val = payload.get("val").unwrap_or(&Value::Null);
            let project_name = as_opt_str(payload, "project_name");
            let doc_title = as_opt_str(payload, "doc_title");
            Ok(Value::String(tool_display::render_mcp_arg(
                key,
                val,
                project_name,
                doc_title,
            )))
        }
        "tool_display.render_modifier_chip" => {
            let key = as_str(payload, "key");
            let val = payload.get("val").unwrap_or(&Value::Null);
            Ok(Value::String(tool_display::render_modifier_chip(key, val)))
        }
        "tool_display.mcp_modifier_chips" => {
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let resource = as_str(payload, "resource");
            Ok(json!(tool_display::mcp_modifier_chips(fn_args, resource)))
        }
        "tool_display.mcp_arg_suffix" => {
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let project_name = as_opt_str(payload, "project_name");
            let doc_title = as_opt_str(payload, "doc_title");
            Ok(Value::String(tool_display::mcp_arg_suffix(
                fn_args,
                project_name,
                doc_title,
            )))
        }
        "tool_display.mcp_batch_paths" => {
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let rows: Vec<Value> = tool_display::mcp_batch_paths(fn_args)
                .into_iter()
                .map(|(p, ok)| json!([p, ok]))
                .collect();
            Ok(Value::Array(rows))
        }
        "tool_display.llm_experiment_id" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let policy = payload.get("policy").unwrap_or(&Value::Null);
            Ok(Value::String(tool_display::llm_experiment_id(
                value, policy,
            )))
        }
        "tool_display.llm_complete_retained_evidence" => {
            let evidence = payload.get("evidence").unwrap_or(&Value::Null);
            let policy = payload.get("policy").unwrap_or(&Value::Null);
            let retained_source = as_bool(payload, "retained_source", false);
            Ok(Value::Bool(tool_display::llm_complete_retained_evidence(
                evidence,
                policy,
                retained_source,
            )))
        }
        "tool_display.llm_successful_result" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let tool_result_evidence = payload.get("tool_result_evidence");
            let policy = payload.get("policy").unwrap_or(&Value::Null);
            Ok(Value::Object(tool_display::llm_successful_result(
                value,
                tool_result_evidence,
                policy,
            )))
        }
        "tool_display.llm_canvas_display" => {
            let fn_name = as_str(payload, "fn_name");
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let tool_content = payload.get("tool_content");
            let tool_result_evidence = payload.get("tool_result_evidence");
            let policy = payload.get("policy").unwrap_or(&Value::Null);
            let (label, meta) = tool_display::llm_canvas_display(
                fn_name,
                fn_args,
                tool_content,
                tool_result_evidence,
                policy,
            );
            Ok(json!({"label": label, "meta": Value::Object(meta)}))
        }
        "tool_display.compose_mcp_display" => {
            let fn_name = as_str(payload, "fn_name");
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let tool_content = payload.get("tool_content");
            let tool_result_evidence = payload.get("tool_result_evidence");
            let project_name = as_opt_str(payload, "project_name");
            let doc_title = as_opt_str(payload, "doc_title");
            let policy = payload.get("policy").unwrap_or(&Value::Null);
            let (display, matched) = tool_display::compose_mcp_display(
                fn_name,
                fn_args,
                tool_content,
                tool_result_evidence,
                project_name,
                doc_title,
                policy,
            );
            Ok(json!({"display": display, "matched": matched}))
        }
        "tool_display.short_url" => {
            let url_str = as_str(payload, "url_str");
            let max_len = as_usize(payload, "max_len", 50);
            Ok(Value::String(tool_display::short_url(url_str, max_len)))
        }
        "tool_display.render" => {
            let family = as_str(payload, "family");
            let fn_name = as_str(payload, "fn_name");
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let (display, meta) = tool_display::render_tool_display(family, fn_name, fn_args);
            Ok(json!({"display": display, "meta": meta}))
        }
        "tool_display.format_persisted_read_labels" => {
            let items = as_slice(payload, "items");
            Ok(Value::String(tool_display::format_persisted_read_labels(
                items,
            )))
        }
        "tool_display.tool_attention_kind" => {
            let permission = as_str(payload, "permission");
            let is_artifact_tool = as_bool(payload, "is_artifact_tool", false);
            Ok(Value::String(
                tool_display::tool_attention_kind(permission, is_artifact_tool).to_string(),
            ))
        }

        // ------------------------------------------------------------------
        // 5. stream_handler
        // ------------------------------------------------------------------
        "stream_handler.parse_end_turn_reason" => {
            let content = as_str(payload, "content");
            Ok(match stream_handler::parse_end_turn_reason(content) {
                Some(r) => Value::String(r),
                None => Value::Null,
            })
        }
        "stream_handler.is_silent_turn" => {
            let content = as_str(payload, "content");
            Ok(Value::Bool(stream_handler::is_silent_turn(content)))
        }
        "stream_handler.strip_silent_turn_marker" => {
            let content = as_str(payload, "content");
            Ok(Value::String(stream_handler::strip_silent_turn_marker(
                content,
            )))
        }
        "stream_handler.strip_end_turn_marker" => {
            let content = as_str(payload, "content");
            Ok(Value::String(stream_handler::strip_end_turn_marker(
                content,
            )))
        }
        "stream_handler.hold_silent_text_delta_check" => {
            let content = as_str(payload, "content");
            Ok(Value::Bool(stream_handler::hold_silent_text_delta_check(
                content,
            )))
        }
        "stream_handler.round_failed" => {
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            Ok(Value::Bool(stream_handler::round_failed(entry)))
        }
        "stream_handler.is_non_retryable" => {
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            Ok(Value::Bool(stream_handler::is_non_retryable(entry)))
        }
        "stream_handler.uncovered_failure" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            Ok(stream_handler::uncovered_failure(task).unwrap_or(Value::Null))
        }
        "stream_handler.awaiting_human" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            let assistant_msg = payload.get("assistant_msg").unwrap_or(&Value::Null);
            let content = as_str(payload, "content");
            Ok(Value::Bool(stream_handler::awaiting_human(
                task,
                assistant_msg,
                content,
            )))
        }
        "stream_handler.build_stall_nudge_record" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            let round_num = as_i64(payload, "round_num", 0);
            Ok(stream_handler::build_stall_nudge_record(task, round_num))
        }
        "stream_handler.should_nudge_intent_stall" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            let assistant_msg = payload.get("assistant_msg").unwrap_or(&Value::Null);
            let content = as_str(payload, "content");
            let has_external_blocker = as_bool(payload, "has_external_blocker", false);
            let (nudge, reason) = stream_handler::should_nudge_intent_stall(
                task,
                assistant_msg,
                content,
                has_external_blocker,
            );
            Ok(json!({"nudge": nudge, "reason": reason}))
        }
        "stream_handler.strip_tofu_context_envelopes" => {
            let input = as_str(payload, "text");
            Ok(Value::String(stream_handler::strip_tofu_context_envelopes(
                input,
            )))
        }
        "stream_handler.message_text" => {
            let content = payload.get("content").unwrap_or(&Value::Null);
            Ok(Value::String(stream_handler::message_text(content)))
        }
        "stream_handler.user_own_text" => {
            let content = payload.get("content").unwrap_or(&Value::Null);
            Ok(Value::String(stream_handler::user_own_text(content)))
        }
        "stream_handler.last_user_is_smalltalk" => {
            let messages = as_slice(payload, "messages");
            Ok(Value::Bool(stream_handler::last_user_is_smalltalk(
                messages,
            )))
        }
        "stream_handler.is_canned_greeting_reply" => {
            let content = as_str(payload, "content");
            let messages = as_slice(payload, "messages");
            Ok(Value::Bool(stream_handler::is_canned_greeting_reply(
                content, messages,
            )))
        }
        "stream_handler.zero_byte_backoff_base" => {
            let attempt = as_i64(payload, "attempt", 0);
            Ok(json!(stream_handler::zero_byte_backoff_base(attempt)))
        }
        "stream_handler.abnormal_terminal_kind" => {
            let assistant_msg = payload.get("assistant_msg").unwrap_or(&Value::Null);
            let finish_reason = as_str(payload, "finish_reason");
            let task = payload.get("task").unwrap_or(&Value::Null);
            let usage = payload.get("usage");
            Ok(
                match stream_handler::abnormal_terminal_kind(
                    assistant_msg,
                    finish_reason,
                    task,
                    usage,
                ) {
                    Some(k) => Value::String(k.to_string()),
                    None => Value::Null,
                },
            )
        }
        "stream_handler.build_output_limit_continuation" => {
            let assistant_msg = payload.get("assistant_msg").unwrap_or(&Value::Null);
            let base_notice = as_str(payload, "base_notice");
            Ok(stream_handler::build_output_limit_continuation(
                assistant_msg,
                base_notice,
            ))
        }
        "stream_handler.diagnostic_seconds" => {
            let val = payload.get("val");
            let fallback = as_f64(payload, "fallback", 0.0);
            Ok(json!(stream_handler::diagnostic_seconds(val, fallback)))
        }
        "stream_handler.diagnostic_milliseconds" => {
            let val = payload.get("val");
            let fallback_seconds = as_f64(payload, "fallback_seconds", 0.0);
            Ok(json!(stream_handler::diagnostic_milliseconds(
                val,
                fallback_seconds
            )))
        }
        "stream_handler.stream_diagnostics" => {
            let usage = payload.get("usage");
            Ok(stream_handler::stream_diagnostics(usage))
        }
        "stream_handler.build_abnormal_retry_phase_fields" => {
            let model = as_str(payload, "model");
            let elapsed_ms = as_f64(payload, "elapsed_ms", 0.0);
            let route_id = as_str(payload, "route_id");
            let route_mode = as_str(payload, "route_mode");
            let failure_stage = as_str(payload, "failure_stage");
            let semantic_progress_timeout = as_bool(payload, "semantic_progress_timeout", false);
            let semantic_stall_s = as_f64(payload, "semantic_stall_s", 0.0);
            let request_elapsed_s = as_f64(payload, "request_elapsed_s", 0.0);
            let is_zero_byte = as_bool(payload, "is_zero_byte", false);
            let retry_count = as_i64(payload, "retry_count", 0);
            let retry_cap = as_i64(payload, "retry_cap", 0);
            let retry_bucket = as_str(payload, "retry_bucket");
            let backoff_seconds = as_f64(payload, "backoff_seconds", 0.0);
            Ok(stream_handler::build_abnormal_retry_phase_fields(
                model,
                elapsed_ms,
                route_id,
                route_mode,
                failure_stage,
                semantic_progress_timeout,
                semantic_stall_s,
                request_elapsed_s,
                is_zero_byte,
                retry_count,
                retry_cap,
                retry_bucket,
                backoff_seconds,
            ))
        }
        "stream_handler.classify_empty_abnormal_stream" => {
            let usage = payload.get("usage");
            let round_thinking_len = as_usize(payload, "round_thinking_len", 0);
            let round_content = as_str(payload, "round_content");
            let stream_elapsed_ms = as_f64(payload, "stream_elapsed_ms", 0.0);
            let stream_anomaly = as_bool(payload, "stream_anomaly", false);
            let semantic_progress_timeout = as_bool(payload, "semantic_progress_timeout", false);
            let is_zero_byte = as_bool(payload, "is_zero_byte", false);
            let phase_retry_count = as_i64(payload, "phase_retry_count", 0);
            let no_actionable_streak = as_i64(payload, "no_actionable_streak", 0);
            let model = as_str(payload, "model");
            let round_num = as_i64(payload, "round_num", 0);
            let trace_id = as_str(payload, "trace_id");
            let route_id = as_str(payload, "route_id");
            let route_mode = as_str(payload, "route_mode");
            let failure_stage = as_str(payload, "failure_stage");
            Ok(stream_handler::classify_empty_abnormal_stream(
                usage,
                round_thinking_len,
                round_content,
                stream_elapsed_ms,
                stream_anomaly,
                semantic_progress_timeout,
                is_zero_byte,
                phase_retry_count,
                no_actionable_streak,
                model,
                round_num,
                trace_id,
                route_id,
                route_mode,
                failure_stage,
            ))
        }
        "stream_handler.compatibility_usage_from_typed_stream" => {
            let usage = payload.get("usage");
            let stream_state = as_str(payload, "state");
            let saw_done = as_bool(payload, "saw_done", false);
            let saw_finish_reason = as_bool(payload, "saw_finish_reason", false);
            let malformed_frame_count = as_i64(payload, "malformed_frame_count", 0);
            let semantic_idle_timeout_ms = as_i64(payload, "semantic_idle_timeout_ms", 0);
            let tool_payload_missing_cause = as_str(payload, "tool_payload_missing_cause");
            Ok(stream_handler::compatibility_usage_from_typed_stream(
                usage,
                stream_state,
                saw_done,
                saw_finish_reason,
                malformed_frame_count,
                semantic_idle_timeout_ms,
                tool_payload_missing_cause,
            ))
        }

        // ------------------------------------------------------------------
        // 6. llm_fallback
        // ------------------------------------------------------------------
        "llm_fallback.project_usage_for_round_record" => {
            llm_fallback::rpc_project_usage_for_round_record(payload)
        }
        "llm_fallback.response_route_projection" => {
            llm_fallback::rpc_response_route_projection(payload)
        }
        "llm_fallback.subscription_attribution" => {
            llm_fallback::rpc_subscription_attribution(payload)
        }
        "llm_fallback.build_charge_record" => llm_fallback::rpc_build_charge_record(payload),
        "llm_fallback.build_round_usage_projection" => {
            llm_fallback::rpc_build_round_usage_projection(payload)
        }
        "llm_fallback.turn_input_is_automatic" => {
            llm_fallback::rpc_turn_input_is_automatic(payload)
        }
        "llm_fallback.build_model_refusal_envelope_spec" => {
            llm_fallback::rpc_build_model_refusal_envelope_spec(payload)
        }
        "llm_fallback.build_gateway_block_envelope_spec" => {
            llm_fallback::rpc_build_gateway_block_envelope_spec(payload)
        }
        "llm_fallback.fallback_max_429_attempts" => {
            llm_fallback::rpc_fallback_max_429_attempts(payload)
        }
        "llm_fallback.get_pool_rescue_model" => llm_fallback::rpc_get_pool_rescue_model(payload),
        "llm_fallback.should_flag_empty_stop_for_retry" => {
            llm_fallback::rpc_should_flag_empty_stop_for_retry(payload)
        }
        "llm_fallback.history_digest" => llm_fallback::rpc_history_digest(payload),
        "llm_fallback.retry_primary_for_messages" => {
            llm_fallback::rpc_retry_primary_for_messages(payload)
        }
        "llm_fallback.prepare_switch_back" => llm_fallback::rpc_prepare_switch_back(payload),
        "llm_fallback.decide_request_model" => llm_fallback::rpc_decide_request_model(payload),
        "llm_fallback.build_model_switch_plan" => {
            llm_fallback::rpc_build_model_switch_plan(payload)
        }
        "llm_fallback.build_invalid_image_envelope_spec" => {
            llm_fallback::rpc_build_invalid_image_envelope_spec(payload)
        }
        "llm_fallback.build_failed_fallback_context" => {
            llm_fallback::rpc_build_failed_fallback_context(payload)
        }

        // ------------------------------------------------------------------
        // 7. executor
        // ------------------------------------------------------------------
        "executor.content_summary" => executor::rpc_content_summary(payload),
        "executor.claim_owner_decision" => executor::rpc_claim_owner_decision(payload),
        "executor.http_retry_after_action" => executor::rpc_http_retry_after_action(payload),
        "executor.effect_inspection_action" => executor::rpc_effect_inspection_action(payload),
        "executor.restart_unstarted_spec" => executor::rpc_restart_unstarted_spec(payload),
        "executor.unknown_effect_spec" => executor::rpc_unknown_effect_spec(payload),
        "executor.classify_tool_timeout_spec" => executor::rpc_classify_tool_timeout_spec(payload),
        "executor.classify_tool_exception_spec" => {
            executor::rpc_classify_tool_exception_spec(payload)
        }
        "executor.build_simple_meta" => executor::rpc_build_simple_meta(payload),
        "executor.resolve_finalize_status_and_timing" => {
            executor::rpc_resolve_finalize_status_and_timing(payload)
        }
        "executor.generate_tool_summary" => executor::rpc_generate_tool_summary(payload),
        "executor.file_recovery_fingerprint" => executor::rpc_file_recovery_fingerprint(payload),
        "executor.extract_file_recovery_sources" => {
            executor::rpc_extract_file_recovery_sources(payload)
        }
        "executor.validate_file_recovery_source" => {
            executor::rpc_validate_file_recovery_source(payload)
        }
        "executor.extract_file_recovery_observation_candidates" => {
            executor::rpc_extract_file_recovery_observation_candidates(payload)
        }
        "executor.resolve_direct_audit_status" => {
            executor::rpc_resolve_direct_audit_status(payload)
        }
        "executor.ledger_phase" => executor::rpc_ledger_phase(payload),

        // ------------------------------------------------------------------
        // 8. manager
        // ------------------------------------------------------------------
        "manager.public_tool_nudge_evidence" => manager::rpc_public_tool_nudge_evidence(payload),
        "manager.terminal_state_log_summary" => manager::rpc_terminal_state_log_summary(payload),
        "manager.is_post_tool_state_evidence" => manager::rpc_is_post_tool_state_evidence(payload),
        "manager.is_post_settlement_observer_event" => {
            manager::rpc_is_post_settlement_observer_event(payload)
        }
        "manager.assign_message_ids" => manager::rpc_assign_message_ids(payload),
        "manager.find_message_by_id" => manager::rpc_find_message_by_id(payload),
        "manager.strip_base64_for_snapshot" => manager::rpc_strip_base64_for_snapshot(payload),
        "manager.advance_phase_snapshot" => manager::rpc_advance_phase_snapshot(payload),
        "manager.opaque_reasoning_replay_tokens" => {
            manager::rpc_opaque_reasoning_replay_tokens(payload)
        }
        "manager.compute_total_prompt_tokens" => manager::rpc_compute_total_prompt_tokens(payload),
        "manager.dispatch_retry_phase_spec" => manager::rpc_dispatch_retry_phase_spec(payload),
        "manager.model_request_complete_fields" => {
            manager::rpc_model_request_complete_fields(payload)
        }
        "manager.tool_wire_projection_fields" => manager::rpc_tool_wire_projection_fields(payload),
        "manager.waiting_phase_fields" => manager::rpc_waiting_phase_fields(payload),
        "manager.evaluate_terminal_stamp" => manager::rpc_evaluate_terminal_stamp(payload),
        "manager.interruption_reason" => manager::rpc_interruption_reason(payload),
        "manager.normalize_pending_resume_ids" => {
            manager::rpc_normalize_pending_resume_ids(payload)
        }
        "manager.reaper_safe_wait_s" => manager::rpc_reaper_safe_wait_s(payload),
        "manager.filter_orphan_running_results" => {
            manager::rpc_filter_orphan_running_results(payload)
        }
        "manager.extract_last_user_query" => manager::rpc_extract_last_user_query(payload),
        "manager.build_birth_meta" => manager::rpc_build_birth_meta(payload),

        // ------------------------------------------------------------------
        // 9. handlers (gates, gateway, artifacts, presenters)
        // ------------------------------------------------------------------
        "handlers.collect_target_paths" => gates::rpc_collect_target_paths(payload),
        "handlers.read_target_paths" => gates::rpc_read_target_paths(payload),
        "handlers.covered_read_paths" => gates::rpc_covered_read_paths(payload),
        "handlers.result_indicates_success" => gates::rpc_result_indicates_success(payload),
        "handlers.successful_paths" => gates::rpc_successful_paths(payload),
        "handlers.restore_batch_result_indexes" => gates::rpc_restore_batch_result_indexes(payload),
        "handlers.format_read_gate_refusal" => gates::rpc_format_read_gate_refusal(payload),
        "handlers.format_stale_refusal" => gates::rpc_format_stale_refusal(payload),
        "handlers.build_download_redirect_blocked" => {
            gates::rpc_build_download_redirect_blocked(payload)
        }
        "handlers.build_download_redirect_error" => {
            gates::rpc_build_download_redirect_error(payload)
        }
        "handlers.build_download_redirect_success" => {
            gates::rpc_build_download_redirect_success(payload)
        }
        "handlers.render_bounded_partial_output" => {
            gates::rpc_render_bounded_partial_output(payload)
        }
        "handlers.project_output_artifact_spec" => gates::rpc_project_output_artifact_spec(payload),
        "handlers.parse_code_exec_terminal" => gates::rpc_parse_code_exec_terminal(payload),
        "handlers.fabric_logical_path" => gates::rpc_fabric_logical_path(payload),
        "handlers.fabric_operation_kind" => gates::rpc_fabric_operation_kind(payload),

        "handlers.gateway_llm_round" => gateway::rpc_gateway_llm_round(payload),
        "handlers.execute_gateway_receipt_key" => gateway::rpc_execute_gateway_receipt_key(payload),
        "handlers.schema_name" => gateway::rpc_schema_name(payload),
        "handlers.model_visible_tool_names" => gateway::rpc_model_visible_tool_names(payload),
        "handlers.search_execution_gateway" => gateway::rpc_search_execution_gateway(payload),
        "handlers.search_query_key" => gateway::rpc_search_query_key(payload),
        "handlers.build_fail_open_directory" => gateway::rpc_build_fail_open_directory(payload),
        "handlers.gateway_round_base" => gateway::rpc_gateway_round_base(payload),
        "handlers.approval_summary" => gateway::rpc_approval_summary(payload),
        "handlers.delegated_child_receipt" => gateway::rpc_delegated_child_receipt(payload),
        "handlers.program_input_shapes" => gateway::rpc_program_input_shapes(payload),
        "handlers.program_error_retry_hint" => gateway::rpc_program_error_retry_hint(payload),
        "handlers.program_disabled_payload" => gateway::rpc_program_disabled_payload(payload),

        "handlers.media_descriptors_of" => artifacts::rpc_media_descriptors_of(payload),
        "handlers.mime_ext" => artifacts::rpc_mime_ext(payload),
        "handlers.metadata_refusal" => artifacts::rpc_metadata_refusal(payload),
        "handlers.parse_cursor" => artifacts::rpc_parse_cursor(payload),
        "handlers.normalize_artifact_calls" => artifacts::rpc_normalize_artifact_calls(payload),
        "handlers.allocate_batch_token_budgets" => {
            artifacts::rpc_allocate_batch_token_budgets(payload)
        }
        "handlers.validate_provenance_spans" => artifacts::rpc_validate_provenance_spans(payload),
        "handlers.build_prefix_candidate" => artifacts::rpc_build_prefix_candidate(payload),
        "handlers.build_artifact_error_result" => {
            artifacts::rpc_build_artifact_error_result(payload)
        }

        "handlers.compute_browser_badge" => presenters::rpc_compute_browser_badge(payload),
        "handlers.local_serve_format" => presenters::rpc_local_serve_format(payload),
        "handlers.paper_resolve_document_match" => {
            presenters::rpc_paper_resolve_document_match(payload)
        }
        "handlers.paper_fmt_diagnostics" => presenters::rpc_paper_fmt_diagnostics(payload),
        "handlers.paper_receipt_verdict" => presenters::rpc_paper_receipt_verdict(payload),
        "handlers.paper_layout_verdict" => presenters::rpc_paper_layout_verdict(payload),
        "handlers.paper_import_verdict" => presenters::rpc_paper_import_verdict(payload),
        "handlers.paper_error_text" => presenters::rpc_paper_error_text(payload),
        "handlers.paper_citations_format_search" => {
            presenters::rpc_paper_citations_format_search(payload)
        }
        "handlers.paper_citations_format_audit" => {
            presenters::rpc_paper_citations_format_audit(payload)
        }
        "handlers.paper_scaffold_verdict" => presenters::rpc_paper_scaffold_verdict(payload),
        "handlers.normalize_paper_edits" => presenters::rpc_normalize_paper_edits(payload),
        "handlers.paper_edits_verdict" => presenters::rpc_paper_edits_verdict(payload),
        "handlers.normalize_poll_ids" => presenters::rpc_normalize_poll_ids(payload),
        "handlers.coerce_wait_s" => presenters::rpc_coerce_wait_s(payload),
        "handlers.format_poll_command_section" => {
            presenters::rpc_format_poll_command_section(payload)
        }
        "handlers.format_poll_dashboard" => presenters::rpc_format_poll_dashboard(payload),
        "handlers.format_durable_command_section" => {
            presenters::rpc_format_durable_command_section(payload)
        }
        "handlers.format_fetch_display" => presenters::rpc_format_fetch_display(payload),
        "handlers.format_search_display_for_results" => {
            presenters::rpc_format_search_display_for_results(payload)
        }
        "handlers.vertical_to_sse_payload" => presenters::rpc_vertical_to_sse_payload(payload),
        "handlers.vertical_header_for_llm" => presenters::rpc_vertical_header_for_llm(payload),
        "handlers.oversized_query_refusal" => presenters::rpc_oversized_query_refusal(payload),
        "handlers.prepare_project_image_result" => {
            presenters::rpc_prepare_project_image_result(payload)
        }
        "handlers.normalize_ask_human_options" => {
            presenters::rpc_normalize_ask_human_options(payload)
        }
        "handlers.normalize_batch_questions" => presenters::rpc_normalize_batch_questions(payload),
        "handlers.format_batch_answers" => presenters::rpc_format_batch_answers(payload),
        "handlers.compute_await_post_build" => presenters::rpc_compute_await_post_build(payload),
        "handlers.motion_video_accepted_spec" => {
            presenters::rpc_motion_video_accepted_spec(payload)
        }
        "handlers.resolve_scene_id" => presenters::rpc_resolve_scene_id(payload),
        "handlers.edit_video_note" => presenters::rpc_edit_video_note(payload),
        "handlers.skill_content_is_ok" => presenters::rpc_skill_content_is_ok(payload),

        // ── Wave 2: produce / motion_video ──
        "handlers.work_unit_ref" => produce::rpc_work_unit_ref(payload),
        "handlers.motion_video_badge" => produce::rpc_motion_video_badge(payload),
        "handlers.parse_produce_video_args" => produce::rpc_parse_produce_video_args(payload),
        "handlers.build_produce_video_result" => produce::rpc_build_produce_video_result(payload),
        "handlers.parse_produce_report_args" => produce::rpc_parse_produce_report_args(payload),
        "handlers.build_produce_report_result" => produce::rpc_build_produce_report_result(payload),
        "handlers.parse_produce_slides_args" => produce::rpc_parse_produce_slides_args(payload),
        "handlers.build_produce_slides_result" => produce::rpc_build_produce_slides_result(payload),
        "handlers.parse_edit_slides_args" => produce::rpc_parse_edit_slides_args(payload),
        "handlers.build_batch_edit_slides_result" => {
            produce::rpc_build_batch_edit_slides_result(payload)
        }
        "handlers.parse_patch_slides_args" => produce::rpc_parse_patch_slides_args(payload),
        "handlers.parse_restyle_slides_args" => produce::rpc_parse_restyle_slides_args(payload),
        "handlers.parse_revert_slides_args" => produce::rpc_parse_revert_slides_args(payload),
        "handlers.decorate_slides_mutation_result" => {
            produce::rpc_decorate_slides_mutation_result(payload)
        }
        "handlers.parse_revert_video_args" => produce::rpc_parse_revert_video_args(payload),
        "handlers.parse_edit_video_args" => produce::rpc_parse_edit_video_args(payload),
        "handlers.build_video_revision_error" => produce::rpc_build_video_revision_error(payload),
        "handlers.build_produce_research_result" => {
            produce::rpc_build_produce_research_result(payload)
        }

        // ── Wave 2: search / download / memory / adapter ──
        "handlers.is_textual_content_type" => search_ops::rpc_is_textual_content_type(payload),
        "handlers.looks_soft_blocked" => search_ops::rpc_looks_soft_blocked(payload),
        "handlers.looks_like_html_download" => search_ops::rpc_looks_like_html_download(payload),
        "handlers.ext_for_asset" => search_ops::rpc_ext_for_asset(payload),
        "handlers.safe_filename" => search_ops::rpc_safe_filename(payload),
        "handlers.build_staged_asset_payload" => {
            search_ops::rpc_build_staged_asset_payload(payload)
        }
        "handlers.classify_download_exception" => {
            search_ops::rpc_classify_download_exception(payload)
        }
        "handlers.build_fetch_soft_block_result" => {
            search_ops::rpc_build_fetch_soft_block_result(payload)
        }
        "handlers.normalize_search_depth" => search_ops::rpc_normalize_search_depth(payload),
        "handlers.classify_search_batch_progress" => {
            search_ops::rpc_classify_search_batch_progress(payload)
        }
        "handlers.prepare_web_search_batch" => search_ops::rpc_prepare_web_search_batch(payload),
        "handlers.normalize_fetch_batch_urls" => {
            search_ops::rpc_normalize_fetch_batch_urls(payload)
        }
        "handlers.validate_fetch_url_arg" => search_ops::rpc_validate_fetch_url_arg(payload),
        "handlers.build_download_receipt_payload" => {
            search_ops::rpc_build_download_receipt_payload(payload)
        }
        "handlers.memory_format_create_outcome" => {
            search_ops::rpc_memory_format_create_outcome(payload)
        }
        "handlers.memory_format_update_outcome" => {
            search_ops::rpc_memory_format_update_outcome(payload)
        }
        "handlers.memory_format_merge_outcome" => {
            search_ops::rpc_memory_format_merge_outcome(payload)
        }
        "handlers.is_error_result_text" => search_ops::rpc_is_error_result_text(payload),
        "handlers.extract_lead_refusal" => search_ops::rpc_extract_lead_refusal(payload),

        // ── Wave 2: gateway / project / code_exec / poll / human / agents ──
        "handlers.build_gateway_receipt_from_round" => {
            gateway_project::rpc_build_gateway_receipt_from_round(payload)
        }
        "handlers.build_batch_rejected_receipts" => {
            gateway_project::rpc_build_batch_rejected_receipts(payload)
        }
        "handlers.mint_program_run_record" => gateway_project::rpc_mint_program_run_record(payload),
        "handlers.merge_capability_availability" => {
            gateway_project::rpc_merge_capability_availability(payload)
        }
        "handlers.evaluate_repeated_search_notice" => {
            gateway_project::rpc_evaluate_repeated_search_notice(payload)
        }
        "handlers.build_program_error_envelope_spec" => {
            gateway_project::rpc_build_program_error_envelope_spec(payload)
        }
        "handlers.build_remote_run_command_meta" => {
            gateway_project::rpc_build_remote_run_command_meta(payload)
        }
        "handlers.build_fabric_tool_args" => gateway_project::rpc_build_fabric_tool_args(payload),
        "handlers.build_batch_gate_skip_note" => {
            gateway_project::rpc_build_batch_gate_skip_note(payload)
        }
        "handlers.format_check_background_result" => {
            gateway_project::rpc_format_check_background_result(payload)
        }
        "handlers.build_poll_foreign_refusal" => {
            gateway_project::rpc_build_poll_foreign_refusal(payload)
        }
        "handlers.format_kill_handle_outcome" => {
            gateway_project::rpc_format_kill_handle_outcome(payload)
        }
        "handlers.build_background_completion_envelope" => {
            gateway_project::rpc_build_background_completion_envelope(payload)
        }
        "handlers.requests_nonblocking" => gateway_project::rpc_requests_nonblocking(payload),
        "handlers.build_ask_human_batch_summary" => {
            gateway_project::rpc_build_ask_human_batch_summary(payload)
        }
        "handlers.clip_human_text" => gateway_project::rpc_clip_human_text(payload),
        "handlers.build_todo_write_meta" => gateway_project::rpc_build_todo_write_meta(payload),
        "handlers.compute_swarm_badge" => gateway_project::rpc_compute_swarm_badge(payload),
        "handlers.extract_spawn_launch_receipt" => {
            gateway_project::rpc_extract_spawn_launch_receipt(payload)
        }

        // ── Wave 2: manager_ops ──
        "manager.build_result_meta_base" => manager_ops::rpc_build_result_meta_base(payload),
        "manager.prepare_checkpoint_state" => manager_ops::rpc_prepare_checkpoint_state(payload),
        "manager.parse_checkpoint_response" => manager_ops::rpc_parse_checkpoint_response(payload),
        "manager.validate_route_policy_spec" => {
            manager_ops::rpc_validate_route_policy_spec(payload)
        }
        "manager.project_running_tasks" => manager_ops::rpc_project_running_tasks(payload),
        "manager.project_running_conversation_tasks" => {
            manager_ops::rpc_project_running_conversation_tasks(payload)
        }
        "manager.begin_live_text_paragraph" => manager_ops::rpc_begin_live_text_paragraph(payload),
        "manager.reconcile_readopt_seq" => manager_ops::rpc_reconcile_readopt_seq(payload),
        "manager.select_evictable_task_ids" => manager_ops::rpc_select_evictable_task_ids(payload),
        "manager.build_schema_rejected_fields" => {
            manager_ops::rpc_build_schema_rejected_fields(payload)
        }
        "manager.build_floor_discarded_billing" => {
            manager_ops::rpc_build_floor_discarded_billing(payload)
        }
        "manager.compute_coalescer_max_chars" => {
            manager_ops::rpc_compute_coalescer_max_chars(payload)
        }

        // ── Wave 2: pipeline_ops (commit_round, stream_handler, conv_message_builder, tool_display, llm_fallback, executor, segments) ──
        "commit_round.task_round_has_opaque_writer" => {
            pipeline_ops::rpc_task_round_has_opaque_writer(payload)
        }
        "commit_round.extract_turn_mod_summary" => {
            pipeline_ops::rpc_extract_turn_mod_summary(payload)
        }
        "commit_round.filter_fh_changes" => pipeline_ops::rpc_filter_fh_changes(payload),
        "commit_round.merge_fh_additions" => pipeline_ops::rpc_merge_fh_additions(payload),
        "commit_round.build_lane_sync_advisories" => {
            pipeline_ops::rpc_build_lane_sync_advisories(payload)
        }
        "stream_handler.is_zero_byte_stream" => pipeline_ops::rpc_is_zero_byte_stream(payload),
        "stream_handler.build_continuation_prompt" => {
            pipeline_ops::rpc_build_continuation_prompt(payload)
        }
        "stream_handler.plan_response_artifact_recovery" => {
            pipeline_ops::rpc_plan_response_artifact_recovery(payload)
        }
        "stream_handler.plan_missing_tool_payload_recovery" => {
            pipeline_ops::rpc_plan_missing_tool_payload_recovery(payload)
        }
        "stream_handler.plan_incomplete_tool_stream_recovery" => {
            pipeline_ops::rpc_plan_incomplete_tool_stream_recovery(payload)
        }
        "stream_handler.plan_stream_anomaly_recovery" => {
            pipeline_ops::rpc_plan_stream_anomaly_recovery(payload)
        }
        "conv_message_builder.assemble_assistant_messages" => {
            pipeline_ops::rpc_assemble_assistant_messages(payload)
        }
        "tool_display.build_round_and_event_fields" => {
            pipeline_ops::rpc_build_round_and_event_fields(payload)
        }
        "tool_display.workflow_tool_labels" => pipeline_ops::rpc_workflow_tool_labels(payload),
        "llm_fallback.build_refusal_fallback_note" => {
            pipeline_ops::rpc_build_refusal_fallback_note(payload)
        }
        "executor.resolve_tool_error_message" => {
            pipeline_ops::rpc_resolve_tool_error_message(payload)
        }
        "executor.resolve_tool_terminal_state" => {
            pipeline_ops::rpc_resolve_tool_terminal_state(payload)
        }
        "segments.build_continuation_prose_entry" => {
            pipeline_ops::rpc_build_continuation_prose_entry(payload)
        }
        "segments.prepare_injected_note_entry" => {
            pipeline_ops::rpc_prepare_injected_note_entry(payload)
        }

        // Wave 3 pure-domain helpers
        "handlers.format_skill_install_result" => {
            crate::wave3_ops::rpc_format_skill_install_result(payload)
        }
        "handlers.skill_search_badge_and_receipt" => {
            crate::wave3_ops::rpc_skill_search_badge_and_receipt(payload)
        }
        "handlers.format_local_serve_outcome" => {
            crate::wave3_ops::rpc_format_local_serve_outcome(payload)
        }
        "handlers.local_serve_content_is_ok" => {
            crate::wave3_ops::rpc_local_serve_content_is_ok(payload)
        }
        "handlers.build_gateway_repair_audit_detail" => {
            crate::wave3_ops::rpc_build_gateway_repair_audit_detail(payload)
        }
        "handlers.project_tool_postprocess_meta" => {
            crate::wave3_ops::rpc_project_tool_postprocess_meta(payload)
        }
        "handlers.merge_progress_chunks" => crate::wave3_ops::rpc_merge_progress_chunks(payload),
        "handlers.compute_command_progress_timing" => {
            crate::wave3_ops::rpc_compute_command_progress_timing(payload)
        }
        "manager.compute_event_envelope_defaults" => {
            crate::wave3_ops::rpc_compute_event_envelope_defaults(payload)
        }
        "manager.build_model_request_start_fields" => {
            crate::wave3_ops::rpc_build_model_request_start_fields(payload)
        }
        "manager.build_observer_isolation_receipt" => {
            crate::wave3_ops::rpc_build_observer_isolation_receipt(payload)
        }
        "manager.build_waiting_model_phase" => {
            crate::wave3_ops::rpc_build_waiting_model_phase(payload)
        }
        "manager.build_limit_learned_detail" => {
            crate::wave3_ops::rpc_build_limit_learned_detail(payload)
        }
        "llm_fallback.build_fallback_reason" => {
            crate::wave3_ops::rpc_build_fallback_reason(payload)
        }
        "llm_fallback.build_pool_rescue_stamps" => {
            crate::wave3_ops::rpc_build_pool_rescue_stamps(payload)
        }
        "conv_message_builder.slice_branch_messages" => {
            crate::wave3_ops::rpc_slice_branch_messages(payload)
        }

        // ------------------------------------------------------------------
        // Wave 4 pure-domain helpers (handlers, stream/llm, pipeline, manager)
        // ------------------------------------------------------------------
        // Wave 4 Cluster 1A: handlers/ (project, tool_gateway, _human, motion_video, gates)
        "handlers.plan_remote_run_command" => {
            crate::wave4_handlers_a::rpc_plan_remote_run_command(payload)
        }
        "handlers.format_remote_run_command_outcome" => {
            crate::wave4_handlers_a::rpc_format_remote_run_command_outcome(payload)
        }
        "handlers.prepare_remote_project_tool_call" => {
            crate::wave4_handlers_a::rpc_prepare_remote_project_tool_call(payload)
        }
        "handlers.resolve_fabric_workspace_target" => {
            crate::wave4_handlers_a::rpc_resolve_fabric_workspace_target(payload)
        }
        "handlers.extract_fabric_placement_context" => {
            crate::wave4_handlers_a::rpc_extract_fabric_placement_context(payload)
        }
        "handlers.plan_fabric_ssh_action" => {
            crate::wave4_handlers_a::rpc_plan_fabric_ssh_action(payload)
        }
        "handlers.format_fabric_ssh_result" => {
            crate::wave4_handlers_a::rpc_format_fabric_ssh_result(payload)
        }
        "handlers.evaluate_project_remote_preflight" => {
            crate::wave4_handlers_a::rpc_evaluate_project_remote_preflight(payload)
        }
        "handlers.plan_batch_edit_gate_outcome" => {
            crate::wave4_handlers_a::rpc_plan_batch_edit_gate_outcome(payload)
        }
        "handlers.partition_delegated_gateway_children" => {
            crate::wave4_handlers_a::rpc_partition_delegated_gateway_children(payload)
        }
        "handlers.merge_delegated_and_executed_receipts" => {
            crate::wave4_handlers_a::rpc_merge_delegated_and_executed_receipts(payload)
        }
        "handlers.plan_program_limits_and_init" => {
            crate::wave4_handlers_a::rpc_plan_program_limits_and_init(payload)
        }
        "handlers.settle_program_outcome" => {
            crate::wave4_handlers_a::rpc_settle_program_outcome(payload)
        }
        "handlers.annotate_disabled_gateway_error" => {
            crate::wave4_handlers_a::rpc_annotate_disabled_gateway_error(payload)
        }
        "handlers.evaluate_program_gate" => {
            crate::wave4_handlers_a::rpc_evaluate_program_gate(payload)
        }
        "handlers.compose_execute_gateway_settlement" => {
            crate::wave4_handlers_a::rpc_compose_execute_gateway_settlement(payload)
        }
        "handlers.finalize_search_tools_payload" => {
            crate::wave4_handlers_a::rpc_finalize_search_tools_payload(payload)
        }
        "handlers.prepare_ask_human_request" => {
            crate::wave4_handlers_a::rpc_prepare_ask_human_request(payload)
        }
        "handlers.build_ask_human_outcome" => {
            crate::wave4_handlers_a::rpc_build_ask_human_outcome(payload)
        }
        "handlers.build_withdraw_question_outcome" => {
            crate::wave4_handlers_a::rpc_build_withdraw_question_outcome(payload)
        }
        "handlers.parse_motion_video_tool_args" => {
            crate::wave4_handlers_a::rpc_parse_motion_video_tool_args(payload)
        }
        "handlers.format_motion_video_tool_result" => {
            crate::wave4_handlers_a::rpc_format_motion_video_tool_result(payload)
        }
        "handlers.build_video_revision_result" => {
            crate::wave4_handlers_a::rpc_build_video_revision_result(payload)
        }
        "handlers.validate_deck_manifest" => {
            crate::wave4_handlers_a::rpc_validate_deck_manifest(payload)
        }
        "handlers.plan_produce_work_unit_submission" => {
            crate::wave4_handlers_a::rpc_plan_produce_work_unit_submission(payload)
        }
        "handlers.extract_read_gate_candidates_from_rounds" => {
            crate::wave4_handlers_a::rpc_extract_read_gate_candidates_from_rounds(payload)
        }
        "handlers.extract_read_gate_candidates_from_messages" => {
            crate::wave4_handlers_a::rpc_extract_read_gate_candidates_from_messages(payload)
        }
        "handlers.evaluate_read_gate_targets" => {
            crate::wave4_handlers_a::rpc_evaluate_read_gate_targets(payload)
        }
        "handlers.extract_batch_edit_targets" => {
            crate::wave4_handlers_a::rpc_extract_batch_edit_targets(payload)
        }
        "handlers.partition_flagged_edits" => {
            crate::wave4_handlers_a::rpc_partition_flagged_edits(payload)
        }

        // Wave 4 Cluster 1B: handlers/ (search, artifacts, code_exec, poll, memory, background, misc, mcp)
        "handlers.build_download_outcome" => {
            crate::wave4_handlers_b::rpc_build_download_outcome(payload)
        }
        "handlers.check_fetch_url_scheme" => {
            crate::wave4_handlers_b::rpc_check_fetch_url_scheme(payload)
        }
        "handlers.classify_fetch_url_outcome" => {
            crate::wave4_handlers_b::rpc_classify_fetch_url_outcome(payload)
        }
        "handlers.prepare_web_search_options" => {
            crate::wave4_handlers_b::rpc_prepare_web_search_options(payload)
        }
        "handlers.finalize_web_search_outcome" => {
            crate::wave4_handlers_b::rpc_finalize_web_search_outcome(payload)
        }
        "handlers.validate_browser_staging_receipt" => {
            crate::wave4_handlers_b::rpc_validate_browser_staging_receipt(payload)
        }
        "handlers.assemble_web_search_result" => {
            crate::wave4_handlers_b::rpc_assemble_web_search_result(payload)
        }
        "handlers.format_fetch_url_content" => {
            crate::wave4_handlers_b::rpc_format_fetch_url_content(payload)
        }
        "handlers.assemble_fetch_batch_parts" => {
            crate::wave4_handlers_b::rpc_assemble_fetch_batch_parts(payload)
        }
        "handlers.validate_and_format_server_download" => {
            crate::wave4_handlers_b::rpc_validate_and_format_server_download(payload)
        }
        "handlers.dedup_batch_result_bodies" => {
            crate::wave4_handlers_b::rpc_dedup_batch_result_bodies(payload)
        }
        "handlers.retain_fetch_sources_plan" => {
            crate::wave4_handlers_b::rpc_retain_fetch_sources_plan(payload)
        }
        "handlers.format_focused_fetch_passages" => {
            crate::wave4_handlers_b::rpc_format_focused_fetch_passages(payload)
        }
        "handlers.fetch_failure_text" => crate::wave4_handlers_b::rpc_fetch_failure_text(payload),
        "handlers.finalize_artifact_batch_wrapper" => {
            crate::wave4_handlers_b::rpc_finalize_artifact_batch_wrapper(payload)
        }
        "handlers.compute_artifact_refit_limit" => {
            crate::wave4_handlers_b::rpc_compute_artifact_refit_limit(payload)
        }
        "handlers.build_artifact_unavailable_result" => {
            crate::wave4_handlers_b::rpc_build_artifact_unavailable_result(payload)
        }
        "handlers.finalize_artifact_handler_view" => {
            crate::wave4_handlers_b::rpc_finalize_artifact_handler_view(payload)
        }
        "handlers.append_bounded_partial_output" => {
            crate::wave4_handlers_b::rpc_append_bounded_partial_output(payload)
        }
        "handlers.build_code_exec_terminal_meta" => {
            crate::wave4_handlers_b::rpc_build_code_exec_terminal_meta(payload)
        }
        "handlers.build_code_exec_preflight_meta" => {
            crate::wave4_handlers_b::rpc_build_code_exec_preflight_meta(payload)
        }
        "handlers.format_kill_background_result" => {
            crate::wave4_handlers_b::rpc_format_kill_background_result(payload)
        }
        "handlers.build_poll_dashboard_meta" => {
            crate::wave4_handlers_b::rpc_build_poll_dashboard_meta(payload)
        }
        "handlers.assemble_poll_sections" => {
            crate::wave4_handlers_b::rpc_assemble_poll_sections(payload)
        }
        "handlers.format_kill_batch_outcome" => {
            crate::wave4_handlers_b::rpc_format_kill_batch_outcome(payload)
        }
        "handlers.plan_memory_operation" => {
            crate::wave4_handlers_b::rpc_plan_memory_operation(payload)
        }
        "handlers.format_memory_outcome" => {
            crate::wave4_handlers_b::rpc_format_memory_outcome(payload)
        }
        "handlers.is_round_awaiting_stdin" => {
            crate::wave4_handlers_b::rpc_is_round_awaiting_stdin(payload)
        }
        "handlers.evaluate_command_handoff_state" => {
            crate::wave4_handlers_b::rpc_evaluate_command_handoff_state(payload)
        }
        "handlers.format_background_completion_envelope" => {
            crate::wave4_handlers_b::rpc_format_background_completion_envelope(payload)
        }
        "handlers.build_browser_tool_meta" => {
            crate::wave4_handlers_b::rpc_build_browser_tool_meta(payload)
        }
        "handlers.build_paper_build_request" => {
            crate::wave4_handlers_b::rpc_build_paper_build_request(payload)
        }
        "handlers.format_paper_build_outcome" => {
            crate::wave4_handlers_b::rpc_format_paper_build_outcome(payload)
        }
        "handlers.finalize_skill_tool_outcome" => {
            crate::wave4_handlers_b::rpc_finalize_skill_tool_outcome(payload)
        }
        "handlers.plan_agent_desktop_outcome" => {
            crate::wave4_handlers_b::rpc_plan_agent_desktop_outcome(payload)
        }
        "handlers.validate_mcp_local_path_declaration" => {
            crate::wave4_handlers_b::rpc_validate_mcp_local_path_declaration(payload)
        }
        "handlers.evaluate_mcp_local_path_policy" => {
            crate::wave4_handlers_b::rpc_evaluate_mcp_local_path_policy(payload)
        }
        "handlers.format_mcp_local_path_receipt" => {
            crate::wave4_handlers_b::rpc_format_mcp_local_path_receipt(payload)
        }
        "handlers.format_paper_citation_insert_outcome" => {
            crate::wave4_handlers_b::rpc_format_paper_citation_insert_outcome(payload)
        }
        "handlers.format_paper_quality_outcome" => {
            crate::wave4_handlers_b::rpc_format_paper_quality_outcome(payload)
        }
        "handlers.validate_overleaf_write_capability" => {
            crate::wave4_handlers_b::rpc_validate_overleaf_write_capability(payload)
        }
        "handlers.validate_overleaf_write_receipt" => {
            crate::wave4_handlers_b::rpc_validate_overleaf_write_receipt(payload)
        }

        // Wave 4 Cluster 2: stream_handler/ & llm_fallback/
        "stream_handler.plan_program_continuation" => {
            crate::wave4_stream_llm::rpc_plan_program_continuation(payload)
        }
        "stream_handler.plan_prose_continuation" => {
            crate::wave4_stream_llm::rpc_plan_prose_continuation(payload)
        }
        "stream_handler.plan_direct_stream_exit" => {
            crate::wave4_stream_llm::rpc_plan_direct_stream_exit(payload)
        }
        "stream_handler.plan_abnormal_terminal_recovery" => {
            crate::wave4_stream_llm::rpc_plan_abnormal_terminal_recovery(payload)
        }
        "stream_handler.plan_output_limit_recovery" => {
            crate::wave4_stream_llm::rpc_plan_output_limit_recovery(payload)
        }
        "stream_handler.plan_empty_abnormal_recovery" => {
            crate::wave4_stream_llm::rpc_plan_empty_abnormal_recovery(payload)
        }
        "stream_handler.extract_steer_authors_to_verify" => {
            crate::wave4_stream_llm::rpc_extract_steer_authors_to_verify(payload)
        }
        "stream_handler.evaluate_silence_turn_eligibility" => {
            crate::wave4_stream_llm::rpc_evaluate_silence_turn_eligibility(payload)
        }
        "stream_handler.plan_terminal_silence_control" => {
            crate::wave4_stream_llm::rpc_plan_terminal_silence_control(payload)
        }
        "stream_handler.evaluate_closed_stream_state" => {
            crate::wave4_stream_llm::rpc_evaluate_closed_stream_state(payload)
        }
        "stream_handler.validate_recovery_decision" => {
            crate::wave4_stream_llm::rpc_validate_recovery_decision(payload)
        }
        "llm_fallback.plan_primary_error_settlement" => {
            crate::wave4_stream_llm::rpc_plan_primary_error_settlement(payload)
        }
        "llm_fallback.finalize_failed_fallback_envelope" => {
            crate::wave4_stream_llm::rpc_finalize_failed_fallback_envelope(payload)
        }
        "llm_fallback.plan_same_request_rebuild_args" => {
            crate::wave4_stream_llm::rpc_plan_same_request_rebuild_args(payload)
        }
        "llm_fallback.plan_reactive_compact_step" => {
            crate::wave4_stream_llm::rpc_plan_reactive_compact_step(payload)
        }
        "llm_fallback.build_round_result" => {
            crate::wave4_stream_llm::rpc_build_round_result(payload)
        }
        "llm_fallback.plan_primary_failure_route" => {
            crate::wave4_stream_llm::rpc_plan_primary_failure_route(payload)
        }
        "llm_fallback.plan_configured_fallback_transition" => {
            crate::wave4_stream_llm::rpc_plan_configured_fallback_transition(payload)
        }
        "llm_fallback.plan_configured_fallback_error" => {
            crate::wave4_stream_llm::rpc_plan_configured_fallback_error(payload)
        }
        "llm_fallback.plan_pool_rescue_launch" => {
            crate::wave4_stream_llm::rpc_plan_pool_rescue_launch(payload)
        }
        "llm_fallback.settle_pool_rescue_result" => {
            crate::wave4_stream_llm::rpc_settle_pool_rescue_result(payload)
        }

        // Wave 4 Cluster 3: conv_message_builder, segments, tool_display, executor, commit_round
        "conv_message_builder.prepare_transform_plan" => {
            crate::wave4_pipeline::rpc_prepare_transform_plan(payload)
        }
        "conv_message_builder.finalize_user_message" => {
            crate::wave4_pipeline::rpc_finalize_user_message(payload)
        }
        "conv_message_builder.prepare_and_assemble_assistant_messages" => {
            crate::wave4_pipeline::rpc_prepare_and_assemble_assistant_messages(payload)
        }
        "conv_message_builder.transform_message_batch" => {
            crate::wave4_pipeline::rpc_transform_message_batch(payload)
        }
        "segments.release_continuation_prose" => {
            crate::wave4_pipeline::rpc_release_continuation_prose(payload)
        }
        "segments.assemble_rounds_and_tail" => {
            crate::wave4_pipeline::rpc_assemble_rounds_and_tail(payload)
        }
        "tool_display.resolve_display_family" => {
            crate::wave4_pipeline::rpc_resolve_display_family(payload)
        }
        "tool_display.split_round_and_event_fields" => {
            crate::wave4_pipeline::rpc_split_round_and_event_fields(payload)
        }
        "tool_display.extract_mcp_link_targets" => {
            crate::wave4_pipeline::rpc_extract_mcp_link_targets(payload)
        }
        "tool_display.plan_arg_enrichment" => {
            crate::wave4_pipeline::rpc_plan_arg_enrichment(payload)
        }
        "executor.build_executor_refusal_spec" => {
            crate::wave4_pipeline::rpc_build_executor_refusal_spec(payload)
        }
        "executor.plan_handler_error_outcome" => {
            crate::wave4_pipeline::rpc_plan_handler_error_outcome(payload)
        }
        "executor.build_tool_effect_event" => {
            crate::wave4_pipeline::rpc_build_tool_effect_event(payload)
        }
        "executor.build_effect_reconciliation_payload" => {
            crate::wave4_pipeline::rpc_build_effect_reconciliation_payload(payload)
        }
        "executor.fold_file_recovery_observations" => {
            crate::wave4_pipeline::rpc_fold_file_recovery_observations(payload)
        }
        "executor.build_file_recovery_refusal_spec" => {
            crate::wave4_pipeline::rpc_build_file_recovery_refusal_spec(payload)
        }
        "executor.evaluate_file_recovery_inspection" => {
            crate::wave4_pipeline::rpc_evaluate_file_recovery_inspection(payload)
        }
        "commit_round.build_round_committed_event" => {
            crate::wave4_pipeline::rpc_build_round_committed_event(payload)
        }
        "commit_round.merge_external_file_entries" => {
            crate::wave4_pipeline::rpc_merge_external_file_entries(payload)
        }
        "commit_round.classify_live_stamp_miss" => {
            crate::wave4_pipeline::rpc_classify_live_stamp_miss(payload)
        }

        // Wave 4 Cluster 4: manager/
        "manager.abort_request_attribution" => {
            crate::wave4_manager::rpc_abort_request_attribution(payload)
        }
        "manager.advance_transport_wait_beat" => {
            crate::wave4_manager::rpc_advance_transport_wait_beat(payload)
        }
        "manager.prepare_model_request_start" => {
            crate::wave4_manager::rpc_prepare_model_request_start(payload)
        }
        "manager.build_provider_attempt_event" => {
            crate::wave4_manager::rpc_build_provider_attempt_event(payload)
        }
        "manager.fold_ingress_observation" => {
            crate::wave4_manager::rpc_fold_ingress_observation(payload)
        }
        "manager.settle_stream_completion" => {
            crate::wave4_manager::rpc_settle_stream_completion(payload)
        }
        "manager.evaluate_checkpoint_witness" => {
            crate::wave4_manager::rpc_evaluate_checkpoint_witness(payload)
        }
        "manager.build_checkpoint_payload" => {
            crate::wave4_manager::rpc_build_checkpoint_payload(payload)
        }
        "manager.classify_checkpoint_storage_error" => {
            crate::wave4_manager::rpc_classify_checkpoint_storage_error(payload)
        }
        "manager.classify_terminal_result_diagnostic" => {
            crate::wave4_manager::rpc_classify_terminal_result_diagnostic(payload)
        }
        "manager.build_initial_task_fields" => {
            crate::wave4_manager::rpc_build_initial_task_fields(payload)
        }
        "manager.resolve_routed_model_id" => {
            crate::wave4_manager::rpc_resolve_routed_model_id(payload)
        }
        "manager.project_running_tasks_batch" => {
            crate::wave4_manager::rpc_project_running_tasks_batch(payload)
        }
        "manager.build_reap_verdict_actions" => {
            crate::wave4_manager::rpc_build_reap_verdict_actions(payload)
        }
        "manager.select_pending_terminal_retry_ids" => {
            crate::wave4_manager::rpc_select_pending_terminal_retry_ids(payload)
        }
        "manager.format_orphan_summary" => crate::wave4_manager::rpc_format_orphan_summary(payload),
        "manager.prepare_ordered_event" => crate::wave4_manager::rpc_prepare_ordered_event(payload),
        "manager.should_emit_power_of_two_throttle" => {
            crate::wave4_manager::rpc_should_emit_power_of_two_throttle(payload)
        }
        "manager.plan_partial_checkpoint" => {
            crate::wave4_manager::rpc_plan_partial_checkpoint(payload)
        }
        "manager.ingress_guard_init_state" => {
            crate::wave4_manager::rpc_ingress_guard_init_state(payload)
        }
        "manager.ingress_guard_backoff_s" => {
            crate::wave4_manager::rpc_ingress_guard_backoff_s(payload)
        }
        "manager.ingress_guard_finalize_receipt" => {
            crate::wave4_manager::rpc_ingress_guard_finalize_receipt(payload)
        }
        "manager.parse_pending_resume" => crate::wave4_manager::rpc_parse_pending_resume(payload),
        "manager.dismiss_pending_resume_ids" => {
            crate::wave4_manager::rpc_dismiss_pending_resume_ids(payload)
        }
        "manager.validate_interrupted_birth" => {
            crate::wave4_manager::rpc_validate_interrupted_birth(payload)
        }
        "manager.validate_prepared_restore" => {
            crate::wave4_manager::rpc_validate_prepared_restore(payload)
        }
        "manager.converge_floor_retry_state" => {
            crate::wave4_manager::rpc_converge_floor_retry_state(payload)
        }
        "manager.fold_recovery_rows" => crate::wave4_manager::rpc_fold_recovery_rows(payload),

        // Wave 24: durable registry/event/delivery planners.
        "manager.plan_readopt" => Ok(crate::manager_events::plan_readopt(payload)),
        "manager.plan_withheld_event" => Ok(crate::manager_events::plan_withheld_event(payload)),
        "manager.plan_terminal_event_outcome" => {
            Ok(crate::manager_events::plan_terminal_event_outcome(payload))
        }
        "manager.plan_heavy_task_release" => {
            Ok(crate::manager_events::plan_heavy_task_release(payload))
        }
        "manager.plan_terminal_tool_release" => {
            Ok(crate::manager_events::plan_terminal_tool_release(payload))
        }
        "manager.plan_delivery_submit" => Ok(crate::manager_events::plan_delivery_submit(payload)),
        "manager.plan_delivery_run" => Ok(crate::manager_events::plan_delivery_run(payload)),
        "event_log.plan_prune_page" => Ok(crate::manager_events::plan_prune_page(payload)),
        "event_log.plan_retention_next" => Ok(crate::manager_events::plan_retention_next(payload)),

        other => Err(RpcError::value_error(format!(
            "unknown tofu-tasks-handlers operation: {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_version_and_unknown_op() {
        let mut st = RpcState::new();
        let v = dispatch_op(&mut st, "version", &json!({})).unwrap();
        assert_eq!(v["crate"], "tofu-tasks-handlers");
        assert_eq!(v["requests_served"], 1);
        assert_eq!(v["domains"].as_array().unwrap().len(), 9);

        let err = dispatch_op(&mut st, "nope.unknown", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("unknown"));
    }

    #[test]
    fn dispatch_smoke_across_all_nine_domains() {
        let mut st = RpcState::new();
        assert_eq!(
            dispatch_op(
                &mut st,
                "segments.derive_content",
                &json!({"segments": [{"type": "text", "text": "hi", "deliverable": true}]})
            )
            .unwrap(),
            json!("hi")
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "conv_message_builder.fmt_video_ts",
                &json!({"seconds": 65.0})
            )
            .unwrap(),
            json!("01:05")
        );
        assert!(!dispatch_op(
            &mut st,
            "commit_round.unified_diff_lines",
            &json!({"old_lines": ["a"], "new_lines": ["b"], "context": 1})
        )
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
        assert_eq!(
            dispatch_op(&mut st, "tool_display.one_line", &json!({"text": "a\n  b"})).unwrap(),
            json!("a b")
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "stream_handler.is_silent_turn",
                &json!({"content": "[SILENT]"})
            )
            .unwrap(),
            json!(true)
        );
        assert!(
            dispatch_op(
                &mut st,
                "llm_fallback.history_digest",
                &json!({"messages": [{"role": "user", "content": "hi"}]})
            )
            .unwrap()
            .as_str()
            .unwrap()
            .len()
                >= 16
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "executor.ledger_phase",
                &json!({"effect": {}, "default_phase": "executing"})
            )
            .unwrap(),
            json!("executing")
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "manager.interruption_reason",
                &json!({"status": "cancelled"})
            )
            .unwrap(),
            json!("server_restart")
        );
        assert_eq!(
            dispatch_op(&mut st, "handlers.mime_ext", &json!({"mime": "image/png"})).unwrap(),
            json!("png")
        );
    }

    #[test]
    fn dispatch_smoke_wave4_all_domains() {
        let mut st = RpcState::new();
        assert_eq!(
            dispatch_op(
                &mut st,
                "handlers.check_fetch_url_scheme",
                &json!({"target_url": "https://example.com"})
            )
            .unwrap()["allowed"],
            json!(true)
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "handlers.extract_batch_edit_targets",
                &json!({"fn_args": {"edits": [{"path": "a.py"}]}})
            )
            .unwrap()["unique_raws"],
            json!(["a.py"])
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "stream_handler.evaluate_closed_stream_state",
                &json!({"state": "client_aborted", "round_num": 1})
            )
            .unwrap()["decision"]["stream_state"],
            json!("client_aborted")
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "llm_fallback.build_round_result",
                &json!({"model": "m1", "msg": {"content": "ok"}, "finish_reason": "stop"})
            )
            .unwrap()["model"],
            json!("m1")
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "conv_message_builder.prepare_transform_plan",
                &json!({"raw_messages": []})
            )
            .unwrap()["attachment_count"],
            json!(0)
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "segments.release_continuation_prose",
                &json!({"existing_content": "", "existing_thinking": "", "new_content": "", "new_thinking": ""})
            )
            .unwrap()["released"],
            json!(false)
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "tool_display.resolve_display_family",
                &json!({"fn_name": "run_command", "project_enabled": false})
            )
            .unwrap()["family"],
            json!("code_exec")
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "executor.build_tool_effect_event",
                &json!({"mode": "finish", "returned": true, "effect": {"state": "entered"}})
            )
            .unwrap()["effect"]["state"],
            json!("returned")
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "commit_round.classify_live_stamp_miss",
                &json!({"probe": null})
            )
            .unwrap()["registered"],
            json!(false)
        );
        assert_eq!(
            dispatch_op(
                &mut st,
                "manager.should_emit_power_of_two_throttle",
                &json!({"prev_count": 7})
            )
            .unwrap(),
            json!({"count": 8, "should_log": true})
        );
    }

    #[test]
    fn dispatch_smoke_wave4_extended_existing_ops() {
        let mut st = RpcState::new();
        // 1. manager.build_result_meta_base raw task mode
        let meta = dispatch_op(
            &mut st,
            "manager.build_result_meta_base",
            &json!({
                "task": {
                    "id": "t1",
                    "model": "m1",
                    "_contentEpoch": 3,
                    "usage": {"input_tokens": 10, "_wire_fp": "strip-me"},
                    "apiRounds": [{"usage": {"output_tokens": 5, "_wire_routing": "x"}}],
                },
                "is_conversation_attempt": true,
            }),
        )
        .unwrap();
        assert_eq!(meta["contentEpoch"], 3);
        assert_eq!(meta["usage"], json!({"input_tokens": 10}));
        assert_eq!(meta["apiRounds"][0]["usage"], json!({"output_tokens": 5}));

        // 2. manager.prepare_checkpoint_state extended fields
        let cp = dispatch_op(
            &mut st,
            "manager.prepare_checkpoint_state",
            &json!({"status": "running", "parent_required": false}),
        )
        .unwrap();
        assert_eq!(cp["best_effort_checkpoint"], true);
        assert_eq!(cp["maximum_attempts"], 2);
        assert_eq!(cp["command_options"], json!({"priority": "maintenance"}));

        // 3. manager.waiting_phase_fields extended quota recovery
        let wp = dispatch_op(
            &mut st,
            "manager.waiting_phase_fields",
            &json!({"cooldown_cause": "quota", "cooldown_until": 0.0, "now_epoch": 100.0, "label": "m1"}),
        )
        .unwrap();
        assert_eq!(wp["useWaitPhaseFields"], true);
        assert_eq!(wp["detailKey"], "stream.phase.waitingQuotaRecovery");

        // 4. manager.evaluate_terminal_stamp extended taskUpdates & rejectLog
        let ts = dispatch_op(
            &mut st,
            "manager.evaluate_terminal_stamp",
            &json!({
                "current_status": "running",
                "already_stamped": false,
                "target_status": "done",
                "target_finish_reason": "stop",
                "now": 123.0,
            }),
        )
        .unwrap();
        assert_eq!(ts["accepted"], true);
        assert_eq!(ts["taskUpdates"]["finished_at"], 123.0);

        // 5. commit_round.collect_scan_roots external extraction
        let roots = dispatch_op(
            &mut st,
            "commit_round.collect_scan_roots",
            &json!({
                "project_path": "/tmp/p",
                "live_modified_files": [{"path": "a.tex", "source": "overleaf", "changeId": "chg1"}],
            }),
        )
        .unwrap();
        assert_eq!(roots["external"].as_array().unwrap().len(), 1);

        // 6. handlers.project_tool_postprocess_meta extended
        let pp = dispatch_op(
            &mut st,
            "handlers.project_tool_postprocess_meta",
            &json!({
                "fn_name": "edit_file",
                "tool_content": "ok",
                "tool_content_is_str": true,
                "status": "done",
                "gate_skip_note": "skipped",
                "has_project_path": true,
            }),
        )
        .unwrap();
        assert_eq!(pp["final_status"], "done");
        assert!(pp["prepend_text"].as_str().unwrap().contains("skipped"));

        // 7. llm_fallback.build_model_switch_plan phaseKwargs/eventKwargs
        let sw = dispatch_op(
            &mut st,
            "llm_fallback.build_model_switch_plan",
            &json!({
                "previous_model": "m1",
                "next_model": "m2",
                "fallback_from": "m1",
                "kind": "rate_limit",
                "detail": "429",
            }),
        )
        .unwrap();
        assert!(sw["phaseKwargs"].is_object());
        assert!(sw["eventKwargs"].is_object());

        // 8. executor.classify_tool_exception_spec auto-derivation
        let ex = dispatch_op(
            &mut st,
            "executor.classify_tool_exception_spec",
            &json!({
                "tool_name": "read_file",
                "exc_type": "TimeoutError",
                "exc_detail": "timed out",
                "policy": "read_only",
                "is_timeout_error": true,
            }),
        )
        .unwrap();
        assert_eq!(ex["retryable"], true);
        assert!(ex["message"].as_str().unwrap().contains("TimeoutError"));
    }
}
