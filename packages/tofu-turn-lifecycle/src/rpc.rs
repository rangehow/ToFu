//! JSON-lines RPC dispatcher for `tofu-turn-lifecycle-cli` and pure-Rust callers.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use serde_json::{json, Map, Value};

pub use crate::error::RpcError;
use crate::{
    batch, commitments, continuation, conversations_ext, deliverables, diagnostic,
    domain_batch2_ops, folders, mailbox_progress_ops, progress, project_domain, projection,
    restart_session, review_loops, search_title, secrets, task_history, text, turn_ops,
};

#[derive(Debug, Serialize)]
struct PingInfo {
    service: &'static str,
    version: &'static str,
    operations: Vec<&'static str>,
}

/// Stateless pure-Rust RPC engine exposing every turn-lifecycle and
/// conversation domain operation without any CPython dependency.
#[derive(Debug, Default)]
pub struct RpcEngine;

impl RpcEngine {
    pub fn new() -> Self {
        Self
    }

    pub fn dispatch(&mut self, op: &str, payload: &Value) -> Result<Value, RpcError> {
        match op {
            "ping" => self.op_ping(),
            "text" => self.op_text(payload),
            "projection" => self.op_projection(payload),
            "batch" => self.op_batch(payload),
            "search_title" => self.op_search_title(payload),
            "folders" => self.op_folders(payload),
            "secrets" => self.op_secrets(payload),
            "diagnostic" => self.op_diagnostic(payload),
            "commitments" => self.op_commitments(payload),
            "progress" => self.op_progress(payload),
            "task_history" => self.op_task_history(payload),
            "deliverables" => self.op_deliverables(payload),
            "continuation" => self.op_continuation(payload),
            "review_loops" => self.op_review_loops(payload),
            "restart_session" => self.op_restart_session(payload),
            "project_domain" => self.op_project_domain(payload),
            "conversations_ext" => self.op_conversations_ext(payload),
            "turn_ops" => self.op_turn_ops(payload),
            "mailbox_progress_ops" => self.op_mailbox_progress_ops(payload),
            "domain_batch2_ops" => self.op_domain_batch2_ops(payload),
            other => Err(RpcError::value(format!("unknown operation: {other}"))),
        }
    }

    fn op_ping(&self) -> Result<Value, RpcError> {
        let info = PingInfo {
            service: "tofu-turn-lifecycle-cli",
            version: env!("CARGO_PKG_VERSION"),
            operations: vec![
                "ping",
                "text",
                "projection",
                "batch",
                "search_title",
                "folders",
                "secrets",
                "diagnostic",
                "commitments",
                "progress",
                "task_history",
                "deliverables",
                "continuation",
                "review_loops",
                "restart_session",
                "project_domain",
                "conversations_ext",
                "turn_ops",
                "mailbox_progress_ops",
                "domain_batch2_ops",
            ],
        };
        serde_json::to_value(info).map_err(|e| RpcError::runtime(e.to_string()))
    }

    fn op_text(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "later_turn_preview" => Ok(Value::String(text::later_turn_preview(req_str(
                p, "content",
            )))),
            "collapse_ws" => Ok(Value::String(text::collapse_ws(req_str(p, "text")))),
            "clip_text" => Ok(Value::String(text::clip_text(
                req_str(p, "text"),
                opt_usize(p, "limit", 120),
            ))),
            "clip_body" => Ok(Value::String(text::clip_body(
                req_str(p, "text"),
                opt_usize(p, "limit", 400),
            ))),
            "first_line" => Ok(Value::String(text::first_line(
                req_str(p, "text"),
                opt_usize(p, "limit", 120),
            ))),
            "bounded_utf8" => Ok(Value::String(text::bounded_utf8(
                req_str(p, "text"),
                opt_usize(p, "max_bytes", 16384),
            ))),
            "normalize_project_path" => Ok(Value::String(text::normalize_project_path(req_str(
                p,
                "project_path",
            )))),
            "project_channel_key" => Ok(Value::String(text::project_channel_key(req_str(
                p,
                "project_path",
            )))),
            other => Err(RpcError::value(format!("unknown text action: {other}"))),
        }
    }

    fn op_projection(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "delta_text_fields" => {
                let (c, t) = projection::delta_text_fields(get_v(p, "task"), get_v(p, "previous"));
                Ok(json!({ "content": c, "thinking": t }))
            }
            "later_turn_preview" => Ok(Value::String(
                projection::later_turn_preview_from_projection(get_v(p, "projection")),
            )),
            "projection_injection_records" => Ok(projection::projection_injection_records(
                get_v(p, "records"),
                req_str(p, "channel"),
            )),
            "merge_user_steer_records" => Ok(projection::merge_user_steer_records(
                get_v(p, "previous"),
                get_v(p, "local"),
            )),
            "projection_with_committed_steer_authors" => {
                let (changed, proj) = projection::projection_with_committed_steer_authors(
                    get_v(p, "projection"),
                    get_v(p, "authority"),
                );
                Ok(json!({ "changed": changed, "projection": proj }))
            }
            "projection_provenance" => {
                let (has_prov, prov) =
                    projection::projection_provenance(get_v(p, "task"), get_v(p, "previous"));
                Ok(json!({ "has_provenance": has_prov, "provenance": prov }))
            }
            "is_host_file_change" => Ok(Value::Bool(projection::is_host_file_change(get_v(
                p, "entry",
            )))),
            "local_undo_available" => Ok(Value::Bool(projection::local_undo_available(
                get_v(p, "files"),
                opt_bool(p, "truncated", false),
            ))),
            "file_changes_block" => Ok(projection::file_changes_block(
                req_str(p, "task_id"),
                get_v(p, "projection"),
            )
            .unwrap_or(Value::Null)),
            "is_batch_item_progress" => Ok(Value::Bool(projection::is_batch_item_progress(get_v(
                p, "event",
            )))),
            "task_event_projection_is_progress" => Ok(Value::Bool(
                projection::task_event_projection_is_progress(get_v(p, "event")),
            )),
            "batch_round_key" => Ok(match projection::batch_round_key(get_v(p, "row")) {
                Some((a, b, c, d)) => json!([a, b, c, d]),
                None => Value::Null,
            }),
            "batch_progress_target" => {
                let rows = get_vec(p, "rows");
                let idx =
                    projection::batch_progress_target(&rows, get_v(p, "task"), get_v(p, "event"));
                Ok(match idx {
                    Some(i) => json!(i),
                    None => Value::Null,
                })
            }
            "merge_batch_progress" => {
                let rows = get_vec(p, "rows");
                Ok(Value::Array(projection::merge_batch_progress(
                    &rows,
                    get_v(p, "previous_rows"),
                    get_v(p, "task"),
                    get_v(p, "event"),
                )))
            }
            "trim_tool_round_copy" => Ok(projection::trim_tool_round_copy(get_v(p, "row"))),
            "trimmed_tool_rounds" => {
                let rows = get_vec(p, "rows");
                Ok(Value::Array(projection::trimmed_tool_rounds(&rows)))
            }
            "segments_without_round_mirror" => {
                let segs = get_vec(p, "segments");
                Ok(Value::Array(projection::segments_without_round_mirror(
                    &segs,
                )))
            }
            "is_frame_overflow_error" => Ok(Value::Bool(projection::is_frame_overflow_error(
                req_str(p, "code"),
                req_str(p, "message"),
            ))),
            "is_settleable_budget_refusal" => Ok(Value::Bool(
                projection::is_settleable_budget_refusal(req_str(p, "code"), req_str(p, "message")),
            )),
            "refused_frame_is_loggable" => Ok(Value::Bool(projection::refused_frame_is_loggable(
                req_str(p, "code"),
                req_str(p, "message"),
                opt_bool(p, "has_task_event", false),
                opt_bool(p, "barrier", false),
            ))),
            "carried_evidence_reference" => {
                let st = get_string_vec(p, "structural_types");
                Ok(projection::carried_evidence_reference(
                    req_str(p, "event_kind"),
                    opt_val(p, "task_event"),
                    &st,
                )
                .unwrap_or(Value::Null))
            }
            "projection_update_event_payload" => {
                let dbg = get_string_vec(p, "debug_events");
                let st = get_string_vec(p, "structural_types");
                Ok(projection::projection_update_event_payload(
                    get_v(p, "phase"),
                    req_str(p, "event_kind"),
                    get_v(p, "raw_event"),
                    opt_val(p, "task_event"),
                    &dbg,
                    &st,
                    req_str(p, "reference_key"),
                ))
            }
            "validate_task_projection_state" => {
                Ok(Value::Bool(projection::validate_task_projection_state(
                    get_v(p, "state"),
                    req_str(p, "attempt_id"),
                    opt_i64(p, "user_id", 0),
                    req_str(p, "task_turn_id"),
                )))
            }
            "executor_written_steers" => Ok(
                match projection::executor_written_steers(get_v(p, "task")) {
                    Some((rev, records)) => json!({ "revision": rev, "records": records }),
                    None => Value::Null,
                },
            ),
            "build_projection_state_meta" => Ok(projection::build_projection_state_meta(
                get_v(p, "task"),
                get_v(p, "turn"),
                req_str(p, "attempt_id"),
                opt_i64(p, "user_id", 0),
                opt_i64(p, "projection_revision", 0),
                opt_bool(p, "segments_stable", false),
            )),
            "task_projection_base_pure" => {
                let rounds = get_vec(p, "trimmed_merged_rounds");
                Ok(projection::task_projection_base_pure(
                    get_v(p, "task"),
                    get_v(p, "previous"),
                    opt_val(p, "raw_event"),
                    opt_bool(p, "owns_visible_run_turns", false),
                    &rounds,
                ))
            }
            "task_projection_tail_pure" => Ok(projection::task_projection_tail_pure(
                get_v(p, "projection"),
                get_v(p, "task"),
                get_v(p, "previous"),
                opt_val(p, "raw_event"),
                opt_val(p, "bg_receipt"),
            )),
            "frame_projection_plan" => Ok(projection::frame_projection_plan(
                get_v(p, "source"),
                get_v(p, "previous"),
                get_v(p, "raw_event"),
                opt_bool(p, "slim", false),
                opt_bool(p, "oversize_circuit_open", false),
            )),
            "automatic_recovery_blocker" => Ok(projection::automatic_recovery_blocker(
                get_v(p, "error"),
                opt_val(p, "rejection"),
            )
            .unwrap_or(Value::Null)),
            "select_turn_context_indices" => {
                let turns = get_vec(p, "turns");
                Ok(
                    projection::select_turn_context_indices(&turns, req_str(p, "turn_id"))
                        .unwrap_or(Value::Null),
                )
            }
            "format_later_turn_closure" => {
                let rows = get_vec(p, "rows");
                Ok(projection::format_later_turn_closure(&rows))
            }
            "settlement_fallback_error" => Ok(projection::settlement_fallback_error(
                req_str(p, "cause"),
                req_str(p, "finish"),
                opt_bool(p, "is_dispatch_authority_abort", false),
                req_str(p, "dispatch_stop_detail"),
                get_v(p, "raw_event_detail"),
                get_v(p, "raw_event_content"),
                req_str(p, "model"),
            )),
            "build_settlement_payload" => Ok(projection::build_settlement_payload(
                req_str(p, "status"),
                req_str(p, "outcome"),
                req_str(p, "cause"),
                req_str(p, "evidence"),
                p.get("stream_state").and_then(Value::as_str),
                p.get("finish_reason").and_then(Value::as_str),
                get_v(p, "error"),
                opt_bool(p, "content_tail", false),
                opt_bool(p, "has_thinking", false),
                opt_bool(p, "is_pause_cause", false),
                opt_usize(p, "replayable_rounds_len", 0),
                p.get("blocked_position").and_then(Value::as_i64),
                p.get("blocked_reason").and_then(Value::as_str),
                get_v(p, "gap_round"),
                p.get("kept_boundary").and_then(Value::as_i64),
                opt_val(p, "retained_positions"),
                get_v(p, "retry_chain"),
                req_str(p, "next_turn_id"),
                req_str(p, "next_attempt_id"),
            )),
            other => Err(RpcError::value(format!(
                "unknown projection action: {other}"
            ))),
        }
    }

    fn op_batch(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "authority_lacks_turn_event_batch" => Ok(Value::Bool(
                batch::authority_lacks_turn_event_batch(req_str(p, "code"), req_str(p, "message")),
            )),
            "classify_batch_error" => Ok(Value::String(
                batch::classify_batch_error(
                    req_str(p, "code"),
                    req_str(p, "message"),
                    opt_bool(p, "request_not_dispatched", false),
                    opt_usize(p, "chunk_len", 1),
                    opt_bool(p, "allow_rebase", false),
                )
                .to_owned(),
            )),
            "unknown_batch_prefix_length" => {
                let seqs = get_vec(p, "pending_sequences");
                Ok(
                    match batch::unknown_batch_prefix_length(
                        get_v(p, "marker"),
                        req_str(p, "attempt_id"),
                        &seqs,
                    ) {
                        Some(n) => json!(n),
                        None => Value::Null,
                    },
                )
            }
            "validate_batch_result" => {
                let rows: Vec<i64> = get_vec(p, "chunk_rows")
                    .iter()
                    .filter_map(Value::as_i64)
                    .collect();
                let (status, reason) = batch::validate_batch_result(
                    get_v(p, "result"),
                    &rows,
                    opt_i64(p, "revision", 0),
                );
                Ok(json!({ "status": status, "reason": reason }))
            }
            "unknown_batch_outcome_meta" => {
                let seqs = get_vec(p, "sequences");
                match batch::unknown_batch_outcome_meta(
                    req_str(p, "attempt_id"),
                    get_v(p, "state"),
                    seqs,
                    opt_i64(p, "revision", 0),
                    opt_bool(p, "last_slim", false),
                    opt_bool(p, "progress", false),
                    opt_bool(p, "structural", false),
                ) {
                    Ok(meta) => Ok(meta),
                    Err(msg) => Err(RpcError::storage_integrity(msg)),
                }
            }
            "compare_durable_rows" => {
                let expected = get_i64_string_map(p, "expected");
                let stored = get_i64_string_map(p, "stored");
                let (status, reason) = batch::compare_durable_rows(&expected, &stored);
                Ok(json!({ "status": status, "reason": reason }))
            }
            "bisect_batch_slices" => {
                let slices = batch::bisect_batch_slices(
                    opt_usize(p, "pending_len", 0),
                    opt_usize(p, "refused_size", 0),
                );
                Ok(json!(slices))
            }
            other => Err(RpcError::value(format!("unknown batch action: {other}"))),
        }
    }

    fn op_search_title(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "build_search_text" => Ok(Value::String(search_title::build_search_text(get_v(
                p, "messages",
            )))),
            "msg_text" => Ok(Value::String(search_title::msg_text(
                get_v(p, "msg"),
                opt_bool(p, "prefer_original", false),
            ))),
            "fallback_title" => Ok(Value::String(search_title::fallback_title(get_v(
                p, "messages",
            )))),
            "first_user_text" => Ok(Value::String(search_title::first_user_text(
                get_v(p, "messages"),
                opt_usize(p, "max_chars", 500),
            ))),
            "clean_title" => Ok(Value::String(search_title::clean_title(req_str(p, "raw")))),
            "title_system_prompt" => {
                let lang = p.get("lang").and_then(Value::as_str);
                let map = get_string_map(p, "ui_language_names");
                Ok(Value::String(search_title::title_system_prompt(lang, &map)))
            }
            "thinking_models_from_templates" => {
                let templates = get_vec(p, "templates");
                Ok(json!(search_title::thinking_models_from_templates(
                    &templates
                )))
            }
            "prepare_title_prompt" => {
                let lang = p.get("lang").and_then(Value::as_str);
                let map = get_string_map(p, "ui_language_names");
                Ok(search_title::prepare_title_prompt(
                    get_v(p, "messages"),
                    lang,
                    &map,
                ))
            }
            "evaluate_title_output" => Ok(search_title::evaluate_title_output(
                req_str(p, "raw"),
                req_str(p, "finish_reason"),
                opt_i64(p, "completion_tokens", 0),
                opt_i64(p, "reasoning_tokens", 0),
            )),
            other => Err(RpcError::value(format!(
                "unknown search_title action: {other}"
            ))),
        }
    }

    fn op_folders(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "is_valid_folder_color" => Ok(Value::Bool(folders::is_valid_folder_color(get_v(
                p, "value",
            )))),
            "clean_project_paths" => {
                let paths =
                    folders::clean_project_paths(get_v(p, "raw"), opt_str(p, "field", "roots"))?;
                Ok(json!(paths))
            }
            "validate_folder_updates" => {
                folders::validate_folder_updates(get_v(p, "body"), opt_bool(p, "creating", false))
            }
            "folder_view" => Ok(folders::folder_view(get_v(p, "row"))),
            "folder_list_views" => {
                let views = folders::folder_list_views(
                    get_v(p, "rows"),
                    opt_i64(p, "owner", 0),
                    opt_i64(p, "legacy_owner", 0),
                )?;
                Ok(Value::Array(views))
            }
            "folder_mutate_create" => folders::folder_mutate_create(
                get_v(p, "rows"),
                opt_i64(p, "owner", 0),
                opt_i64(p, "legacy_owner", 0),
                get_v(p, "fields"),
                req_str(p, "folder_id"),
                opt_i64(p, "created_at_ms", 0),
            ),
            "folder_mutate_update" => folders::folder_mutate_update(
                get_v(p, "rows"),
                opt_i64(p, "owner", 0),
                opt_i64(p, "legacy_owner", 0),
                req_str(p, "folder_id"),
                get_v(p, "fields"),
            ),
            "folder_mutate_delete" => folders::folder_mutate_delete(
                get_v(p, "rows"),
                opt_i64(p, "owner", 0),
                opt_i64(p, "legacy_owner", 0),
                req_str(p, "folder_id"),
            ),
            "folder_mutate_reorder" => {
                let ids = get_string_vec(p, "folder_ids");
                folders::folder_mutate_reorder(
                    get_v(p, "rows"),
                    opt_i64(p, "owner", 0),
                    opt_i64(p, "legacy_owner", 0),
                    &ids,
                )
            }
            other => Err(RpcError::value(format!("unknown folders action: {other}"))),
        }
    }

    fn op_secrets(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "secret_findings_b64" => {
                let vault = get_string_pairs(p, "vault_entries");
                let findings = secrets::secret_findings_b64(
                    req_str(p, "name"),
                    req_str(p, "data_b64"),
                    &vault,
                )?;
                Ok(json!(findings))
            }
            "refusal_message" => {
                let findings = get_string_vec(p, "findings");
                Ok(secrets::refusal_message(req_str(p, "name"), &findings)
                    .map(Value::String)
                    .unwrap_or(Value::Null))
            }
            other => Err(RpcError::value(format!("unknown secrets action: {other}"))),
        }
    }

    fn op_diagnostic(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "validate_owner_id" => Ok(json!(diagnostic::validate_owner_id(get_v(p, "user_id"))?)),
            "validate_conversation_id" => Ok(Value::String(diagnostic::validate_conversation_id(
                get_v(p, "conversation_id"),
            )?)),
            "diagnostic_payload" => diagnostic::diagnostic_payload(
                get_v(p, "conversation_id"),
                get_v(p, "user_id"),
                req_str(p, "kind"),
                get_v(p, "revision"),
                get_v(p, "index"),
                get_v(p, "offset"),
                get_v(p, "limit"),
                get_v(p, "source_token"),
            ),
            "terminalize_restored_projection" => {
                let mut val = get_v(p, "value").clone();
                diagnostic::terminalize_restored_projection(&mut val);
                Ok(val)
            }
            "validate_message_page_start" => {
                let before_seq = p.get("before_sequence").and_then(Value::as_i64);
                Ok(json!(diagnostic::validate_message_page_start(
                    get_v(p, "document"),
                    opt_i64(p, "message_count", 0),
                    before_seq,
                )?))
            }
            "validate_turn_usage_payload" => diagnostic::validate_turn_usage_payload(
                get_v(p, "conversation_id"),
                get_v(p, "user_id"),
                get_v(p, "timestamp_gte"),
                get_v(p, "timestamp_lt"),
                get_v(p, "title_fallback_characters"),
            ),
            "validate_turn_usage_projection" => {
                diagnostic::validate_turn_usage_projection(get_v(p, "result"))?;
                Ok(Value::Bool(true))
            }
            "build_list_payload" => diagnostic::build_list_payload(
                get_v(p, "user_id"),
                get_v(p, "ids"),
                get_v(p, "project_path"),
                get_v(p, "title_contains"),
                get_v(p, "updated_at_gte"),
                get_v(p, "updated_at_gt"),
                get_v(p, "created_at_lt"),
                opt_str(p, "order_by", "updated_desc"),
                get_v(p, "limit"),
                opt_bool(p, "include_messages", false),
                get_v(p, "settings_keys"),
            ),
            "validate_catalog_page_args" => diagnostic::validate_catalog_page_args(
                get_v(p, "user_id"),
                get_v(p, "limit"),
                get_v(p, "folder_id"),
                get_v(p, "before_updated_at"),
                get_v(p, "before_id"),
                get_v(p, "settings_keys"),
            ),
            "validate_catalog_query_key" => diagnostic::validate_catalog_query_key(
                get_v(p, "user_id"),
                get_v(p, "limit"),
                get_v(p, "order_by"),
                get_v(p, "settings_keys"),
            ),
            "project_conv_scope_key" => Ok(Value::String(diagnostic::project_conv_scope_key(
                opt_i64(p, "owner", 0),
                req_str(p, "project"),
            ))),
            "project_conv_decode_cursor" => {
                let cursor = p.get("cursor").and_then(Value::as_str);
                let (ts, id) = diagnostic::project_conv_decode_cursor(cursor, req_str(p, "scope"))?;
                Ok(json!({ "timestamp": ts, "id": id }))
            }
            "project_conv_encode_cursor" => {
                Ok(Value::String(diagnostic::project_conv_encode_cursor(
                    req_str(p, "scope"),
                    opt_i64(p, "updated_at", 0),
                    req_str(p, "id"),
                )))
            }
            "project_conv_build_page" => {
                let items = get_vec(p, "items");
                let busy = get_string_vec(p, "busy_ids");
                let ts = p.get("timestamp").and_then(Value::as_i64);
                diagnostic::project_conv_build_page(
                    opt_i64(p, "owner", 0),
                    req_str(p, "project"),
                    req_str(p, "scope"),
                    ts,
                    req_str(p, "identity"),
                    &items,
                    opt_bool(p, "has_more", false),
                    opt_val(p, "origins"),
                    &busy,
                )
            }
            "scheduled_compaction_key" => Ok(Value::String(diagnostic::scheduled_compaction_key(
                req_str(p, "conv_id"),
                opt_i64(p, "user_id", 0),
            ))),
            "validate_scheduled_compaction_row" => diagnostic::validate_scheduled_compaction_row(
                get_v(p, "row"),
                req_str(p, "conv_id"),
                opt_i64(p, "user_id", 0),
            ),
            other => Err(RpcError::value(format!(
                "unknown diagnostic action: {other}"
            ))),
        }
    }

    fn op_commitments(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "due_ms" => Ok(json!(commitments::due_ms(get_v(p, "value"))?)),
            "iso_ms" => Ok(Value::String(commitments::iso_ms(opt_i64(
                p,
                "milliseconds",
                0,
            )))),
            "check_commitments" => {
                commitments::check_commitments(
                    get_v(p, "previous"),
                    get_v(p, "request"),
                    opt_f64(p, "now_seconds", 0.0),
                )?;
                Ok(Value::Bool(true))
            }
            "merge_commitments" => Ok(Value::Array(commitments::merge_commitments(
                get_v(p, "previous"),
                get_v(p, "request"),
                get_v(p, "receipts"),
                opt_i64(p, "now_ms", 0),
            )?)),
            "next_commitments" => Ok(
                match commitments::next_commitments(get_v(p, "board"), get_v(p, "receipts"))? {
                    Some(v) => json!(v),
                    None => Value::Null,
                },
            ),
            "due_commitments" => Ok(Value::Array(commitments::due_commitments(
                get_v(p, "board"),
                get_v(p, "receipts"),
                opt_f64(p, "now_seconds", 0.0),
            )?)),
            "commitment_identity" => {
                let items = get_vec(p, "commitments");
                Ok(Value::String(commitments::commitment_identity(
                    opt_i64(p, "owner", 0),
                    req_str(p, "coordinator_id"),
                    &items,
                )))
            }
            "due_notice_subject" => Ok(commitments::due_notice_subject(req_str(p, "text"))
                .map(Value::String)
                .unwrap_or(Value::Null)),
            "render_due_notice" => {
                let items = get_vec(p, "commitments");
                Ok(Value::String(commitments::render_due_notice(&items)))
            }
            "due_row" => {
                let (row_id, due_iso) = commitments::due_row(
                    opt_i64(p, "owner", 0),
                    req_str(p, "coordinator_id"),
                    opt_f64(p, "moment_seconds", 0.0),
                );
                Ok(json!({ "row_id": row_id, "due_iso": due_iso }))
            }
            other => Err(RpcError::value(format!(
                "unknown commitments action: {other}"
            ))),
        }
    }

    fn op_progress(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "pending_help" => Ok(Value::String(progress::pending_help())),
            "blocker_problem" => {
                let payloads = get_map(p, "blocker_payloads");
                Ok(progress::blocker_problem(get_v(p, "blocker"), &payloads)
                    .map(Value::String)
                    .unwrap_or(Value::Null))
            }
            "generic_action" => Ok(Value::Bool(progress::generic_action(req_str(p, "text")))),
            "task_is_limit" => Ok(Value::Bool(progress::task_is_limit(get_v(p, "task")))),
            "task_is_idle" => {
                let running = get_string_set(p, "running_assignment_ids");
                let phases = get_string_map(p, "dependency_phases");
                Ok(Value::Bool(progress::task_is_idle(
                    get_v(p, "task"),
                    &running,
                    &phases,
                )))
            }
            "idle_task_keys" => {
                let tasks = get_vec(p, "tasks");
                let keys = get_string_vec(p, "keys");
                let running = get_string_set(p, "running_assignment_ids");
                let phases = get_string_map(p, "dependency_phases");
                Ok(json!(progress::idle_task_keys(
                    &tasks, &keys, &running, &phases
                )))
            }
            "reconcile_work_phases" => {
                let mut work = get_v(p, "work").clone();
                let mut rows_opt = p.get("projected_rows").and_then(Value::as_array).cloned();
                let changed = progress::reconcile_work_phases(&mut work, rows_opt.as_mut());
                Ok(json!({
                    "changed": changed,
                    "work": work,
                    "projected_rows": rows_opt,
                }))
            }
            "idle_evidence_inputs" => {
                let rows_opt = p.get("projected_rows").and_then(Value::as_array).cloned();
                let (running, phases) = progress::idle_evidence_inputs(
                    get_v(p, "head"),
                    get_v(p, "work"),
                    rows_opt.as_deref(),
                );
                Ok(json!({
                    "running_assignment_ids": running,
                    "dependency_phases": phases,
                }))
            }
            "board_from_update" => {
                progress::board_from_update(get_v(p, "previous"), get_v(p, "arguments"))
            }
            "board_texts" => Ok(json!(progress::board_texts(get_v(p, "board")))),
            "stored_translations" => {
                let target = p.get("target").and_then(Value::as_str);
                Ok(json!(progress::stored_translations(
                    get_v(p, "value"),
                    target
                )))
            }
            "build_translation" => {
                let target = p.get("target").and_then(Value::as_str);
                let translations = get_string_map(p, "translations");
                Ok(
                    progress::build_translation(target, &translations, get_v(p, "board"))
                        .unwrap_or(Value::Null),
                )
            }
            "head_key" => Ok(Value::String(progress::head_key(
                opt_i64(p, "owner", 0),
                req_str(p, "project"),
            ))),
            "plan_from_board" => Ok(progress::plan_from_board(get_v(p, "board"))),
            "board_from_plan" => {
                let todos = get_vec(p, "todos");
                Ok(progress::board_from_plan(
                    get_v(p, "previous"),
                    &todos,
                    req_str(p, "explanation"),
                )?
                .unwrap_or(Value::Null))
            }
            "check_task_reasons" => {
                let tasks = get_vec(p, "tasks");
                progress::check_task_reasons(&tasks)?;
                Ok(Value::Bool(true))
            }
            "mark_commitments_woken_pure" => {
                let items = get_vec(p, "commitments");
                let (changed, head) = progress::mark_commitments_woken_pure(
                    get_v(p, "head"),
                    &items,
                    opt_i64(p, "now_ms", 0),
                    req_str(p, "via"),
                    req_str(p, "command_id"),
                    req_str(p, "disposition"),
                );
                Ok(json!({ "changed": changed, "head": head }))
            }
            "attach_board_translation_pure" => {
                let texts = get_map(p, "texts");
                Ok(progress::attach_board_translation_pure(
                    get_v(p, "current_head"),
                    get_v(p, "scope"),
                    req_str(p, "target"),
                    &texts,
                )
                .unwrap_or(Value::Null))
            }
            "check_replacement_removals" => {
                progress::check_replacement_removals(get_v(p, "snapshot"), get_v(p, "request"))?;
                Ok(Value::Bool(true))
            }
            "check_checklist_removals" => {
                let todos = get_vec(p, "todos");
                progress::check_checklist_removals(get_v(p, "snapshot"), &todos)?;
                Ok(Value::Bool(true))
            }
            "check_board_patch_conflict" => {
                progress::check_board_patch_conflict(
                    get_v(p, "before"),
                    get_v(p, "current"),
                    get_v(p, "request"),
                )?;
                Ok(Value::Bool(true))
            }
            other => Err(RpcError::value(format!("unknown progress action: {other}"))),
        }
    }

    fn op_task_history(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "title_key" => Ok(Value::String(task_history::title_key(req_str(p, "title")))),
            "unique_key" => Ok(Value::String(task_history::unique_key(
                req_str(p, "title"),
                opt_i64(p, "revision", 0),
                opt_usize(p, "index", 0),
            ))),
            "scope_prefix" => Ok(Value::String(task_history::scope_prefix(get_v(p, "scope")))),
            "returning_key" => {
                let unavailable = get_string_set(p, "unavailable");
                let history = get_map(p, "history");
                Ok(task_history::returning_key(
                    req_str(p, "title"),
                    &unavailable,
                    opt_i64(p, "before_revision", 0),
                    &history,
                )
                .map(Value::String)
                .unwrap_or(Value::Null))
            }
            "plan_transition_match_existing" => {
                let prev_keys = get_string_vec(p, "previous_keys");
                Ok(json!(task_history::plan_transition_match_existing(
                    get_v(p, "previous"),
                    &prev_keys,
                    get_v(p, "board"),
                )))
            }
            "plan_transition_in_memory" => {
                let prev_keys = get_string_vec(p, "previous_keys");
                let history = get_map(p, "history");
                Ok(json!(task_history::plan_transition_in_memory(
                    get_v(p, "previous"),
                    &prev_keys,
                    get_v(p, "board"),
                    &history,
                    opt_bool(p, "use_returning_history", true),
                )))
            }
            "apply_board" => {
                let mut records = get_map(p, "records");
                let prev_keys = get_string_vec(p, "previous_keys");
                let keys = get_string_vec(p, "keys");
                let touched = p.get("touched").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<HashSet<String>>()
                });
                let changed = task_history::apply_board(
                    &mut records,
                    get_v(p, "scope"),
                    get_v(p, "previous"),
                    &prev_keys,
                    get_v(p, "board"),
                    &keys,
                    touched.as_ref(),
                )?;
                Ok(json!({ "records": Value::Object(records), "changed": changed }))
            }
            "fold_boards" => {
                let boards = get_vec(p, "boards");
                let (records, keys) = task_history::fold_boards(get_v(p, "scope"), &boards)?;
                Ok(json!({ "records": Value::Object(records), "keys": keys }))
            }
            "boards_from_rounds_candidates" => {
                let rounds = get_vec(p, "rounds");
                Ok(Value::Array(task_history::boards_from_rounds_candidates(
                    &rounds,
                )))
            }
            "task_texts" => Ok(json!(task_history::task_texts(get_v(p, "record")))),
            "translate_record" => {
                let mut rec = get_v(p, "record").clone();
                let known = get_string_map(p, "known");
                task_history::translate_record(&mut rec, req_str(p, "target"), &known);
                Ok(rec)
            }
            "carry_translation" => {
                let mut rec = get_v(p, "record").clone();
                let target = p.get("target").and_then(Value::as_str);
                task_history::carry_translation(
                    &mut rec,
                    opt_val(p, "stored"),
                    opt_val(p, "board_translation"),
                    target,
                );
                Ok(rec)
            }
            "is_indexed" => Ok(Value::Bool(task_history::is_indexed(
                opt_val(p, "row"),
                get_v(p, "committed"),
            ))),
            "due_outcome" => Ok(task_history::due_outcome(
                get_v(p, "entry"),
                opt_i64(p, "now_ms", 0),
            )
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)),
            "build_history_entry" => task_history::build_history_entry(
                get_v(p, "record"),
                opt_val(p, "board"),
                opt_val(p, "task"),
                opt_i64(p, "now_ms", 0),
            ),
            "validate_history_query" => {
                let groups = get_string_vec(p, "groups");
                let group = p.get("group").and_then(Value::as_str);
                task_history::validate_history_query(
                    &groups,
                    group,
                    get_v(p, "query"),
                    get_v(p, "cursor"),
                )
            }
            "build_history_page" => {
                let groups = get_string_vec(p, "groups");
                let entries = get_vec(p, "entries");
                let group = p.get("group").and_then(Value::as_str);
                let after = p.get("after").and_then(Value::as_array).and_then(|arr| {
                    if arr.len() == 3 {
                        Some((
                            arr[0].as_i64()?,
                            arr[1].as_i64()?,
                            arr[2].as_str()?.to_owned(),
                        ))
                    } else {
                        None
                    }
                });
                Ok(task_history::build_history_page(
                    &groups,
                    opt_usize(p, "page_size", 50),
                    req_str(p, "project_path"),
                    get_v(p, "conversation_id"),
                    get_v(p, "binding_revision"),
                    opt_bool(p, "recorded", false),
                    opt_val(p, "translation"),
                    entries,
                    group,
                    req_str(p, "needle"),
                    after,
                ))
            }
            "report_links_prefix" => Ok(Value::String(task_history::report_links_prefix(
                opt_i64(p, "owner", 0),
                req_str(p, "project_path"),
                req_str(p, "coordinator_id"),
            ))),
            "resolve_report_tasks_pure" => {
                let known = get_vec(p, "known");
                let titles = get_string_vec(p, "titles");
                let (resolved, unresolved) =
                    task_history::resolve_report_tasks_pure(&known, &titles);
                Ok(json!({ "resolved": resolved, "unresolved": unresolved }))
            }
            other => Err(RpcError::value(format!(
                "unknown task_history action: {other}"
            ))),
        }
    }

    fn op_deliverables(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "item_digest" => Ok(Value::String(deliverables::item_digest(req_str(
                p, "item_id",
            )))),
            "source_ref" => Ok(deliverables::source_ref(
                req_str(p, "conversation_id"),
                get_v(p, "turn"),
            )),
            "report_kind" => {
                let kinds = get_string_vec(p, "report_kinds");
                Ok(Value::String(deliverables::report_kind(
                    get_v(p, "turn"),
                    &kinds,
                )))
            }
            "report_item" => {
                let files = get_vec(p, "files");
                let tasks = get_vec(p, "tasks");
                let kinds = get_string_vec(p, "report_kinds");
                Ok(deliverables::report_item(
                    get_v(p, "turn"),
                    req_str(p, "project_path"),
                    &files,
                    &tasks,
                    &kinds,
                    opt_usize(p, "title_max", 120),
                    opt_usize(p, "summary_max", 240),
                ))
            }
            "report_receipts" => Ok(Value::Object(deliverables::report_receipts(get_v(
                p,
                "projection",
            )))),
            "artifact_item" => Ok(deliverables::artifact_item(
                get_v(p, "artifact"),
                req_str(p, "project_path"),
                get_v(p, "source"),
                opt_usize(p, "title_max", 120),
            )
            .unwrap_or(Value::Null)),
            "scan_turn_projection" => {
                let mut artifact_ids = Vec::new();
                let mut texts = Vec::new();
                deliverables::scan_turn_projection(
                    get_v(p, "value"),
                    &mut artifact_ids,
                    &mut texts,
                );
                Ok(json!({ "artifact_ids": artifact_ids, "texts": texts }))
            }
            "own_task_keys" => Ok(json!(deliverables::own_task_keys(
                get_v(p, "item"),
                req_str(p, "project_path"),
            ))),
            "completion_item" => Ok(deliverables::completion_item(
                get_v(p, "task"),
                req_str(p, "project_path"),
                opt_usize(p, "title_max", 120),
                opt_usize(p, "summary_max", 240),
            )),
            "summarize_items" => {
                let items = get_vec(p, "items");
                let board_tasks = get_vec(p, "board_tasks");
                let (groups, other_count) =
                    deliverables::summarize_items(&items, &board_tasks, req_str(p, "project_path"));
                Ok(json!({ "groups": groups, "other_count": other_count }))
            }
            "validate_deliverables_query" => {
                let after = deliverables::validate_deliverables_query(
                    get_v(p, "task"),
                    get_v(p, "cursor"),
                )?;
                Ok(match after {
                    Some((ts, id)) => json!([ts, id]),
                    None => Value::Null,
                })
            }
            "finalize_deliverables_projection" => {
                let items = get_vec(p, "items");
                let receipts = get_map(p, "receipts");
                let links = get_map(p, "links");
                let board_tasks = get_vec(p, "board_tasks");
                let artifacts = get_vec(p, "artifacts");
                let turn_of_artifact = get_map(p, "turn_of_artifact");
                Ok(Value::Array(
                    deliverables::finalize_deliverables_projection(
                        req_str(p, "conversation_id"),
                        req_str(p, "project_path"),
                        items,
                        &receipts,
                        &links,
                        &board_tasks,
                        &artifacts,
                        &turn_of_artifact,
                        opt_usize(p, "title_max", 120),
                        opt_usize(p, "summary_max", 240),
                    ),
                ))
            }
            "paginate_deliverables" => {
                let items = get_vec(p, "items");
                let board_tasks = get_vec(p, "board_tasks");
                let task_filter = p.get("task_filter").and_then(Value::as_str);
                let after = p.get("after").and_then(Value::as_array).and_then(|arr| {
                    if arr.len() == 2 {
                        Some((arr[0].as_i64()?, arr[1].as_str()?.to_owned()))
                    } else {
                        None
                    }
                });
                Ok(deliverables::paginate_deliverables(
                    req_str(p, "conversation_id"),
                    req_str(p, "project_path"),
                    items,
                    &board_tasks,
                    task_filter,
                    after,
                    opt_usize(p, "page_size", 50),
                ))
            }
            other => Err(RpcError::value(format!(
                "unknown deliverables action: {other}"
            ))),
        }
    }

    fn op_continuation(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "phase_line" => Ok(continuation::phase_line(req_str(p, "phase"))
                .map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null)),
            "source_identity" => {
                Ok(continuation::source_identity(get_v(p, "source")).unwrap_or(Value::Null))
            }
            "outcome_ownership" => {
                let tasks = get_vec(p, "tasks");
                let active = get_map(p, "active");
                let dropped = get_vec(p, "dropped");
                let routed = get_string_set(p, "routed");
                Ok(continuation::outcome_ownership(
                    &tasks, &active, &dropped, &routed,
                ))
            }
            "task_is_limit" => Ok(Value::Bool(continuation::task_is_limit(get_v(p, "task")))),
            "blocker_wait" => Ok(continuation::blocker_wait(get_v(p, "blocker"))
                .map(Value::String)
                .unwrap_or(Value::Null)),
            "generic_action" => Ok(Value::Bool(continuation::generic_action(req_str(
                p, "text",
            )))),
            "row_is_idle" => {
                let links = get_string_pairs(p, "links");
                let active_ids = get_string_set(p, "active_ids");
                let assignment_ids = opt_string_set(p, "assignment_ids");
                let phases = opt_string_map(p, "phases");
                let revisions = opt_value_map(p, "revisions");
                Ok(Value::Bool(continuation::row_is_idle(
                    get_v(p, "task"),
                    &links,
                    &active_ids,
                    assignment_ids.as_ref(),
                    phases.as_ref(),
                    revisions.as_ref(),
                )))
            }
            "board_task_line" => {
                let dispatched = opt_dispatched_map(p, "dispatched");
                let assignment_ids = opt_string_set(p, "assignment_ids");
                let active_ids = opt_string_set(p, "active_ids");
                let wake_times = opt_i64_vec(p, "wake_times");
                let phases = opt_string_map(p, "phases");
                let revisions = opt_value_map(p, "revisions");
                let ended_at = opt_i64_map(p, "ended_at");
                Ok(Value::String(continuation::board_task_line(
                    get_v(p, "task"),
                    dispatched.as_ref(),
                    assignment_ids.as_ref(),
                    active_ids.as_ref(),
                    wake_times.as_deref(),
                    phases.as_ref(),
                    revisions.as_ref(),
                    ended_at.as_ref(),
                )))
            }
            "stale_in_progress_lines" => {
                let tasks = get_vec(p, "tasks");
                let active = get_map(p, "active");
                let dispatched = opt_dispatched_map(p, "dispatched");
                let active_ids = get_string_set(p, "active_ids");
                let assignment_ids = opt_string_set(p, "assignment_ids");
                let phases = get_string_map(p, "phases");
                let wake_times = opt_i64_vec(p, "wake_times");
                let ended_at = opt_i64_map(p, "ended_at").unwrap_or_default();
                Ok(json!(continuation::stale_in_progress_lines(
                    &tasks,
                    &active,
                    dispatched.as_ref(),
                    &active_ids,
                    assignment_ids.as_ref(),
                    &phases,
                    wake_times.as_deref(),
                    &ended_at,
                )))
            }
            "review_loop_line" => {
                let known = opt_string_set(p, "known_workers");
                Ok(Value::String(continuation::review_loop_line(
                    get_v(p, "loop_obj"),
                    known.as_ref(),
                )))
            }
            "continuation_context_subject" => Ok(continuation::continuation_context_subject(
                req_str(p, "text"),
            )
            .map(Value::String)
            .unwrap_or(Value::Null)),
            "undispatched_wake_reply" => Ok(Value::Bool(continuation::undispatched_wake_reply(
                get_v(p, "turn"),
            ))),
            "split_wake_content" => Ok(
                match continuation::split_wake_content(req_str(p, "content")) {
                    Some((a, b, c)) => json!([a, b, c]),
                    None => Value::Null,
                },
            ),
            "replay_wake_inputs_apply" => {
                let rows = get_vec(p, "rows");
                let plain_parts: Vec<Option<(String, String, String)>> = get_vec(p, "plain_parts")
                    .into_iter()
                    .map(|item| {
                        let arr = item.as_array()?;
                        if arr.len() == 3 {
                            Some((
                                arr[0].as_str()?.to_owned(),
                                arr[1].as_str()?.to_owned(),
                                arr[2].as_str()?.to_owned(),
                            ))
                        } else {
                            None
                        }
                    })
                    .collect();
                let target_turn_id = p.get("target_turn_id").and_then(Value::as_str);
                Ok(continuation::replay_wake_inputs_apply(
                    &rows,
                    &plain_parts,
                    target_turn_id,
                ))
            }
            "unknown_work_evidence" => Ok(continuation::unknown_work_evidence()),
            "work_evidence_phase" => Ok(Value::String(
                continuation::work_evidence_phase(get_v(p, "view")).to_owned(),
            )),
            "phase_for_unlinked" => Ok(Value::String(
                continuation::phase_for_unlinked(get_v(p, "task")).to_owned(),
            )),
            "owned_assignment" => Ok(Value::Bool(continuation::owned_assignment(
                get_v(p, "row"),
                opt_i64(p, "owner", 0),
                req_str(p, "project"),
                get_v(p, "scope"),
                get_v(p, "tenant_id"),
            ))),
            "progress_stalled_and_unverified" => {
                let rows = get_vec(p, "rows");
                let (stalled, unverified) = continuation::progress_stalled_and_unverified(&rows);
                Ok(json!({ "stalled": stalled, "unverified": unverified }))
            }
            other => Err(RpcError::value(format!(
                "unknown continuation action: {other}"
            ))),
        }
    }

    fn op_review_loops(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "role_checklist" => Ok(Value::String(
                review_loops::role_checklist(req_str(p, "role")).to_owned(),
            )),
            "is_loop_id" => Ok(Value::Bool(review_loops::is_loop_id(get_v(p, "identity")))),
            "loop_id_for" => Ok(Value::String(review_loops::loop_id_for(req_str(
                p,
                "delegation_key",
            )))),
            "reviewer_verdict" => Ok(review_loops::reviewer_verdict(req_str(p, "content"))
                .map(Value::String)
                .unwrap_or(Value::Null)),
            "extract_review_facts" => {
                let facts = review_loops::extract_review_facts(req_str(p, "content"));
                Ok(json!(facts))
            }
            "has_author_impasse" => Ok(Value::Bool(review_loops::has_author_impasse(req_str(
                p, "content",
            )))),
            "reviewer_label" => Ok(Value::String(review_loops::reviewer_label(
                get_v(p, "reviewer"),
                opt_usize(p, "index", 0),
            ))),
            "validate_spec" => review_loops::validate_spec(get_v(p, "review")),
            "reviewer_brief" => Ok(Value::String(review_loops::reviewer_brief(
                get_v(p, "loop_obj"),
                opt_i64(p, "round_number", 1),
                get_v(p, "reviewer"),
                get_v(p, "author"),
            ))),
            "rework_instruction" => {
                let failures = get_string_pairs(p, "failures");
                Ok(Value::String(review_loops::rework_instruction(
                    opt_i64(p, "round_number", 1),
                    &failures,
                )))
            }
            "active_workers" => Ok(Value::Object(review_loops::active_workers(get_v(
                p, "loop_obj",
            )))),
            "worker_status" => Ok(review_loops::worker_status(get_v(p, "view"))
                .map(Value::String)
                .unwrap_or(Value::Null)),
            "pending_workers" => {
                let workers = get_map(p, "workers");
                let views = get_map(p, "views");
                Ok(json!(review_loops::pending_workers(&workers, &views)))
            }
            "loop_summary" => {
                let pending = get_vec(p, "pending");
                let missing = get_vec(p, "missing");
                Ok(review_loops::loop_summary(
                    get_v(p, "loop_obj"),
                    &pending,
                    &missing,
                ))
            }
            "pending_loop_summary" => {
                review_loops::pending_loop_summary(get_v(p, "loop_obj"), get_v(p, "scope"))
            }
            "loop_attempts" => {
                let loops = get_vec(p, "loops");
                Ok(Value::Object(review_loops::loop_attempts(&loops)))
            }
            "evaluate_review_round_verdicts" => {
                let reviewers = get_vec(p, "reviewers");
                let statuses = get_string_map(p, "statuses");
                let uncertified = get_string_map(p, "uncertified");
                Ok(review_loops::evaluate_review_round_verdicts(
                    &reviewers,
                    &statuses,
                    &uncertified,
                    opt_i64(p, "round_number", 1),
                ))
            }
            other => Err(RpcError::value(format!(
                "unknown review_loops action: {other}"
            ))),
        }
    }

    fn op_restart_session(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "unknown_effects_to_review" => Ok(Value::Array(
                restart_session::unknown_effects_to_review(get_v(p, "turn")),
            )),
            "describe_unknown_effects" => {
                let effects = get_vec(p, "effects");
                Ok(Value::String(restart_session::describe_unknown_effects(
                    &effects,
                )))
            }
            "lane_tail_verdict" => {
                let later = get_vec(p, "later_turns");
                let interrupted_at = p.get("interrupted_at").and_then(Value::as_f64);
                Ok(restart_session::lane_tail_verdict(&later, interrupted_at))
            }
            "pause_reason" => {
                Ok(restart_session::pause_reason(get_v(p, "previous_shutdown"))
                    .unwrap_or(Value::Null))
            }
            "merge_restart_candidates" => {
                let named = get_vec(p, "named");
                Ok(Value::Array(restart_session::merge_restart_candidates(
                    &named,
                )))
            }
            "restart_result_row" => Ok(restart_session::restart_result_row(
                get_v(p, "owner"),
                req_str(p, "conversation_id"),
                req_str(p, "outcome"),
                req_str(p, "reason"),
                p.get("disposition").and_then(Value::as_str),
                get_v(p, "turn_id"),
                get_v(p, "attempt_id"),
                get_v(p, "operation"),
                get_v(p, "superseded_by"),
            )),
            "reply_state" => {
                let later = get_vec(p, "later");
                Ok(Value::String(restart_session::reply_state(
                    &later,
                    req_str(p, "input_id"),
                )))
            }
            "format_restart_summary" => {
                let results = get_vec(p, "results");
                Ok(restart_session::format_restart_summary(&results))
            }
            "describe_conversation_state" => {
                let later = get_vec(p, "later");
                let since = p.get("since").and_then(Value::as_f64);
                Ok(Value::String(restart_session::describe_conversation_state(
                    get_v(p, "turn"),
                    &later,
                    get_v(p, "attempt"),
                    since,
                    get_v(p, "selected"),
                )))
            }
            "failed_notice_resume_precheck" => Ok(restart_session::failed_notice_resume_precheck(
                get_v(p, "turn"),
            )),
            "turn_view" => Ok(restart_session::turn_view(get_v(p, "turn"))),
            "attempt_view" => Ok(restart_session::attempt_view(get_v(p, "attempt"))),
            "validate_window_cursor" => {
                let (direction, seq) =
                    restart_session::validate_window_cursor(get_v(p, "arguments"))?;
                Ok(json!({ "direction": direction, "sequence": seq }))
            }
            "session_control_command_id" => {
                let extra_key = p.get("follow_up_extra_key").and_then(Value::as_str);
                let extra_val = p.get("follow_up_extra_value");
                let extra = extra_key.zip(extra_val);
                Ok(Value::String(restart_session::session_control_command_id(
                    opt_i64(p, "owner", 0),
                    req_str(p, "coord_id"),
                    get_v(p, "binding_revision"),
                    req_str(p, "key"),
                    req_str(p, "conversation_id"),
                    req_str(p, "turn_id"),
                    req_str(p, "attempt_id"),
                    req_str(p, "action_name"),
                    get_v(p, "expected"),
                    get_v(p, "resume_anchor"),
                    extra,
                )))
            }
            "held_resume_option" => {
                let (operation, payload) = restart_session::held_resume_option(
                    get_v(p, "turn"),
                    req_str(p, "lead_hold_cause"),
                )?;
                Ok(json!({ "operation": operation, "payload": payload }))
            }
            "validate_session_model_request" => {
                restart_session::validate_session_model_request(get_v(p, "arguments"))
            }
            "worker_phase" => Ok(Value::String(
                restart_session::worker_phase(get_v(p, "row")).to_owned(),
            )),
            "worker_settlement_key" => Ok(restart_session::worker_settlement_key(get_v(p, "row"))),
            "own_workers_filter" => {
                let candidates = get_vec(p, "candidates");
                let origin = p.get("origin_attempt_id").and_then(Value::as_str);
                Ok(Value::Array(restart_session::own_workers_filter(
                    &candidates,
                    get_v(p, "scope"),
                    get_v(p, "tenant_id"),
                    origin,
                )))
            }
            "delegation_key" => Ok(Value::String(restart_session::delegation_key(
                req_str(p, "origin_attempt_id"),
                req_str(p, "idempotency_key"),
            ))),
            other => Err(RpcError::value(format!(
                "unknown restart_session action: {other}"
            ))),
        }
    }

    fn op_project_domain(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "deterministic_work_id" => Ok(Value::String(project_domain::deterministic_work_id(
                req_str(p, "task_id"),
            ))),
            "project_board_projection" => Ok(project_domain::project_board_projection(get_v(
                p,
                "projection",
            ))),
            "project_feed_projection" => Ok(project_domain::project_feed_projection(
                get_v(p, "projection"),
                opt_i64(p, "since_sequence", 0),
                opt_i64(p, "limit", 50),
            )),
            "project_status_projection" => Ok(project_domain::project_status_projection(get_v(
                p,
                "projection",
            ))),
            "project_checker_catalog" => Ok(project_domain::project_checker_catalog(get_v(
                p,
                "projection",
            ))),
            "title_candidate" => {
                let todos = p.get("todos").and_then(Value::as_array).cloned();
                let (title, priority) = project_domain::title_candidate(
                    get_v(p, "task"),
                    todos.as_deref(),
                    req_str(p, "first_path"),
                );
                Ok(json!({ "title": title, "priority": priority }))
            }
            "tool_succeeded" => Ok(Value::Bool(project_domain::tool_succeeded(get_v(
                p,
                "tool_content",
            )))),
            "compose_work_result_summary" => {
                let todos = get_vec(p, "todos");
                Ok(Value::String(project_domain::compose_work_result_summary(
                    req_str(p, "result_summary"),
                    req_str(p, "error_text"),
                    req_str(p, "content_text"),
                    &todos,
                )))
            }
            "render_work_result_lines" => {
                let work_by_id = get_map(p, "work_by_id");
                let titles = get_map(p, "titles");
                Ok(json!(project_domain::render_work_result_lines(
                    get_v(p, "entry"),
                    &work_by_id,
                    &titles,
                    req_str(p, "viewer_conversation_id"),
                )))
            }
            "render_project_context" => {
                let entries = get_vec(p, "entries");
                let titles = get_map(p, "titles");
                let live = opt_string_set(p, "live_conversations");
                Ok(Value::String(project_domain::render_project_context(
                    get_v(p, "projection"),
                    &entries,
                    &titles,
                    req_str(p, "viewer_conversation_id"),
                    live.as_ref(),
                )))
            }
            "validate_checker_definition" => {
                project_domain::validate_checker_definition(get_v(p, "definition"))
            }
            "select_enabled_checkers" => {
                let items = get_vec(p, "items");
                Ok(Value::Array(project_domain::select_enabled_checkers(
                    &items,
                )))
            }
            "is_message_id" => Ok(Value::Bool(project_domain::is_message_id(get_v(
                p, "value",
            )))),
            "mailbox_binding_key" => Ok(Value::String(project_domain::mailbox_binding_key(
                opt_i64(p, "owner", 0),
                req_str(p, "project"),
                req_str(p, "recipient"),
            ))),
            "valid_messages" => {
                let states = get_string_vec(p, "input_states");
                let decisions = get_string_vec(p, "decisions");
                Ok(Value::Bool(project_domain::valid_messages(
                    get_v(p, "messages"),
                    &states,
                    &decisions,
                    opt_usize(p, "message_chars", 4000),
                )))
            }
            "claim_locator" => {
                let (claim_id, ticket) = project_domain::claim_locator(get_v(p, "locator"))?;
                Ok(json!({ "claim_id": claim_id, "ticket": ticket }))
            }
            "normalize_and_validate_head" => {
                let states = get_string_vec(p, "input_states");
                let decisions = get_string_vec(p, "decisions");
                project_domain::normalize_and_validate_head(
                    get_v(p, "value"),
                    get_v(p, "binding"),
                    opt_i64(p, "segment_size", 50),
                    &states,
                    &decisions,
                    opt_usize(p, "message_chars", 4000),
                )
            }
            "ticket_position" => Ok(json!(project_domain::ticket_position(
                get_v(p, "head"),
                opt_i64(p, "ticket", 0),
            ))),
            "render_wake_notice" => Ok(Value::String(project_domain::render_wake_notice(opt_i64(
                p, "count", 0,
            )))),
            "render_project_message_block" => {
                let role = p.get("sender_role").and_then(Value::as_str);
                Ok(Value::String(project_domain::render_project_message_block(
                    get_v(p, "message"),
                    req_str(p, "cross_project_label"),
                    role,
                )))
            }
            "prepare_submit_message" => project_domain::prepare_submit_message(
                req_str(p, "mailbox_key"),
                req_str(p, "sender"),
                get_v(p, "args"),
                req_str(p, "task_id"),
                req_str(p, "sender_project"),
                opt_i64(p, "now_ms", 0),
                opt_usize(p, "max_chars", 4000),
                opt_usize(p, "max_bytes", 16384),
            ),
            "report_digest" => Ok(Value::String(project_domain::report_digest(get_v(
                p, "value",
            )))),
            "report_head_key" => Ok(Value::String(project_domain::report_head_key(
                opt_i64(p, "owner", 0),
                req_str(p, "project"),
            ))),
            "report_intent_key" => Ok(Value::String(project_domain::report_intent_key(
                get_v(p, "scope"),
                req_str(p, "idempotency_key"),
            ))),
            "coordination_identity" => {
                let (norm, key) = project_domain::coordination_identity(
                    opt_i64(p, "user_id", 0),
                    get_v(p, "path"),
                )?;
                Ok(json!({ "project_path": norm, "key": key }))
            }
            "coordination_request_lines" => {
                Ok(Value::String(project_domain::coordination_request_lines(
                    get_v(p, "source"),
                    opt_bool(p, "router", false),
                )))
            }
            "guidance_constants" => Ok(json!({
                "owner_turn_guidance": project_domain::OWNER_TURN_GUIDANCE,
                "coordinator_role_guidance": project_domain::COORDINATOR_ROLE_GUIDANCE,
                "coordinator_question_discipline": project_domain::COORDINATOR_QUESTION_DISCIPLINE,
            })),
            other => Err(RpcError::value(format!(
                "unknown project_domain action: {other}"
            ))),
        }
    }

    fn op_conversations_ext(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "validate_search_page_query" => conversations_ext::validate_search_page_query(
                get_v(p, "query"),
                get_v(p, "cursor"),
                opt_i64(p, "user_id", 0),
                opt_usize(p, "max_chars", 512),
                opt_usize(p, "max_terms", 32),
                opt_usize(p, "page_results", 50),
            ),
            "extract_search_hit_ids" => conversations_ext::extract_search_hit_ids(
                get_v(p, "page"),
                opt_usize(p, "page_results", 50),
            ),
            "assemble_search_page" => {
                let hits = get_vec(p, "hits");
                let documents = get_vec(p, "documents");
                conversations_ext::assemble_search_page(get_v(p, "page"), &hits, &documents)
            }
            "summary_assignment_view" => {
                Ok(conversations_ext::summary_assignment_view(get_v(p, "view")))
            }
            "worker_identity" => {
                let (cid, dig) =
                    conversations_ext::worker_identity(get_v(p, "scope"), req_str(p, "key"));
                Ok(json!({ "conversation_id": cid, "digest": dig }))
            }
            "prepare_worker_create" => conversations_ext::prepare_worker_create(
                get_v(p, "scope"),
                get_v(p, "arguments"),
                get_v(p, "folder"),
            ),
            "work_receipt" => Ok(conversations_ext::work_receipt(
                get_v(p, "view"),
                req_str(p, "decision"),
                req_str(p, "next_step"),
            )),
            "review_receipt" => Ok(conversations_ext::review_receipt(get_v(p, "view"))),
            "refusal_payload" => Ok(conversations_ext::refusal_payload(
                req_str(p, "name"),
                req_str(p, "error_str"),
                req_str(p, "error_type"),
                p.get("code").and_then(Value::as_str),
                p.get("details"),
                p.get("execution_started"),
                p.get("recovery"),
            )),
            "settled_failure_from_turn" => Ok(conversations_ext::settled_failure_from_turn(get_v(
                p, "turn",
            ))),
            "wait_instruction" => {
                let settled = get_vec(p, "settled");
                let running = get_vec(p, "running");
                let delivering = get_vec(p, "delivering");
                let unchanged = get_vec(p, "unchanged");
                let named = get_string_set(p, "named");
                Ok(Value::String(conversations_ext::wait_instruction(
                    req_str(p, "status"),
                    &settled,
                    &running,
                    &delivering,
                    &unchanged,
                    &named,
                    opt_bool(p, "yields", false),
                )))
            }
            "build_get_document_payload" => conversations_ext::build_get_document_payload(
                get_v(p, "conversation_id"),
                get_v(p, "user_id"),
                opt_bool(p, "include_messages", true),
                get_v(p, "message_window"),
                get_v(p, "before_sequence"),
                get_v(p, "anchor_turn_id"),
                opt_i64(p, "max_window", 500),
            ),
            "validate_anchored_window" => {
                let msgs = get_vec(p, "messages");
                conversations_ext::validate_anchored_window(
                    get_v(p, "page"),
                    &msgs,
                    req_str(p, "turn_id"),
                )
            }
            "validate_activity_counts_args" => conversations_ext::validate_activity_counts_args(
                get_v(p, "user_id"),
                get_v(p, "updated_at_gte"),
                get_v(p, "day_boundaries_ms"),
                get_v(p, "created_at_lt"),
                get_v(p, "limit"),
                opt_usize(p, "max_intervals", 366),
            ),
            "validate_activity_counts_result" => {
                conversations_ext::validate_activity_counts_result(
                    get_v(p, "result"),
                    opt_i64(p, "limit", 10_000),
                    opt_usize(p, "interval_count", 0),
                )
            }
            "validate_search_ids_args" => conversations_ext::validate_search_ids_args(
                get_v(p, "query"),
                get_v(p, "user_id"),
                get_v(p, "limit"),
            ),
            "validate_search_ids_result" => Ok(json!(
                conversations_ext::validate_search_ids_result(get_v(p, "hits"))?
            )),
            "validate_repo_search_page_result" => {
                conversations_ext::validate_repo_search_page_result(get_v(p, "page"))?;
                Ok(Value::Bool(true))
            }
            "validate_mailbox_segment" => {
                let states = get_string_vec(p, "input_states");
                let decisions = get_string_vec(p, "decisions");
                conversations_ext::validate_mailbox_segment(
                    get_v(p, "value"),
                    get_v(p, "binding"),
                    opt_i64(p, "number", 0),
                    opt_usize(p, "size", 50),
                    &states,
                    &decisions,
                    opt_usize(p, "message_chars", 4000),
                )?;
                Ok(Value::Bool(true))
            }
            "validate_mailbox_pending_index" => {
                conversations_ext::validate_mailbox_pending_index(
                    get_v(p, "value"),
                    get_v(p, "binding"),
                )?;
                Ok(Value::Bool(true))
            }
            "compute_sync_pending" => {
                let senders = get_map(p, "senders");
                let msgs = get_vec(p, "messages");
                Ok(conversations_ext::compute_sync_pending(
                    &senders,
                    opt_i64(p, "number", 0),
                    opt_i64(p, "size", 50),
                    &msgs,
                ))
            }
            "apply_confirm_messages" => {
                let rows = get_vec(p, "rows");
                let wanted = get_string_set(p, "wanted_ids");
                Ok(conversations_ext::apply_confirm_messages(
                    &rows,
                    &wanted,
                    req_str(p, "task_id"),
                    opt_i64(p, "round_num", 0),
                    req_str(p, "turn_id"),
                    req_str(p, "attempt_id"),
                    opt_i64(p, "now_ms", 0),
                    req_str(p, "auto_accept_note"),
                ))
            }
            "validate_consider_args" => {
                let decisions = get_string_vec(p, "decisions");
                conversations_ext::validate_consider_args(get_v(p, "args"), &decisions)
            }
            "apply_consider_message" => conversations_ext::apply_consider_message(
                get_v(p, "message"),
                req_str(p, "decision"),
                req_str(p, "note"),
                opt_i64(p, "expected", 0),
                req_str(p, "task_id"),
                opt_i64(p, "now_ms", 0),
            ),
            "validate_coordination_record" => {
                conversations_ext::validate_coordination_record(
                    get_v(p, "row"),
                    opt_i64(p, "user_id", 0),
                    req_str(p, "path"),
                )?;
                Ok(Value::Bool(true))
            }
            "validate_coordination_create_args" => {
                conversations_ext::validate_coordination_create_args(
                    get_v(p, "expected_revision"),
                    get_v(p, "command_id"),
                    get_v(p, "folder_id"),
                )?;
                Ok(Value::Bool(true))
            }
            "validate_coordination_bind_args" => {
                conversations_ext::validate_coordination_bind_args(
                    get_v(p, "conversation_id"),
                    get_v(p, "expected_revision"),
                    get_v(p, "command_id"),
                )?;
                Ok(Value::Bool(true))
            }
            "extract_worker_policy_settings" => Ok(
                conversations_ext::extract_worker_policy_settings(get_v(p, "settings")),
            ),
            "compute_report_head_change" => conversations_ext::compute_report_head_change(
                get_v(p, "original"),
                get_v(p, "scope"),
                get_v(p, "pointer"),
                p.get("read_id").and_then(Value::as_str),
            ),
            "format_report_read_latest" => conversations_ext::format_report_read_latest(
                get_v(p, "scope"),
                get_v(p, "head"),
                get_v(p, "turn"),
                opt_usize(p, "translated_limit", 160),
            ),
            "settings_command_id" => Ok(Value::String(conversations_ext::settings_command_id(
                req_str(p, "conversation_id"),
                opt_i64(p, "user_id", 0),
                get_v(p, "before"),
                get_v(p, "after"),
            ))),
            "validate_promote_decision" => conversations_ext::validate_promote_decision(
                req_str(p, "decision_id"),
                req_str(p, "text"),
                req_str(p, "checker_id"),
                opt_i64(p, "checker_version", 0),
                req_str(p, "source_conversation_id"),
                req_str(p, "source_turn_id"),
            ),
            "validate_watch_add" => conversations_ext::validate_watch_add(
                req_str(p, "item_id"),
                req_str(p, "kind"),
                req_str(p, "text"),
                req_str(p, "source_conversation_id"),
                opt_i64(p, "now_ms", 0),
            ),
            "validate_watch_update" => conversations_ext::validate_watch_update(
                get_v(p, "current"),
                p.get("text").and_then(Value::as_str),
                p.get("status").and_then(Value::as_str),
                opt_val(p, "latest_result"),
                opt_i64(p, "now_ms", 0),
            ),
            "replayed_task_projection" => Ok(conversations_ext::replayed_task_projection(get_v(
                p, "task",
            ))),
            "extract_recovery_active_work" => Ok(Value::Array(
                conversations_ext::extract_recovery_active_work(get_v(p, "snapshot"))?,
            )),
            "recovery_finish_summary" => Ok(Value::String(
                conversations_ext::recovery_finish_summary(req_str(p, "status"), get_v(p, "error")),
            )),
            "validate_control_session_args" => {
                conversations_ext::validate_control_session_args(get_v(p, "arguments"))
            }
            "shape_control_session_receipt" => {
                Ok(conversations_ext::shape_control_session_receipt(
                    req_str(p, "conversation_id"),
                    req_str(p, "action_name"),
                    req_str(p, "command_id"),
                    get_v(p, "result"),
                    req_str(p, "hold_next_step"),
                ))
            }
            "resume_conversation_precheck" => {
                let later = get_vec(p, "later");
                Ok(conversations_ext::resume_conversation_precheck(
                    get_v(p, "owner"),
                    req_str(p, "conversation_id"),
                    get_v(p, "turn"),
                    &later,
                    get_v(p, "attempt"),
                    p.get("expected_attempt_id").and_then(Value::as_str),
                ))
            }
            "validate_parallel_index_page" => {
                Ok(json!(conversations_ext::validate_parallel_index_page(
                    get_v(p, "page"),
                    req_str(p, "repo_key"),
                    opt_usize(p, "page_rows_limit", 100),
                )?))
            }
            "filter_parallel_candidates" => {
                let page = get_vec(p, "page");
                let doc_seqs = get_map(p, "doc_sequences");
                let records = get_map(p, "records");
                let keys = get_string_set(p, "board_keys");
                Ok(Value::Array(conversations_ext::filter_parallel_candidates(
                    &page,
                    &doc_seqs,
                    &records,
                    opt_i64(p, "repo_owner", 0),
                    req_str(p, "repo_project"),
                    get_v(p, "scope"),
                    get_v(p, "latest_id"),
                    get_v(p, "tenant_id"),
                    &keys,
                )?))
            }
            "assignment_problem_check" => {
                let active = get_string_set(p, "active_statuses");
                Ok(conversations_ext::assignment_problem_check(
                    get_v(p, "assignment"),
                    req_str(p, "project"),
                    opt_i64(p, "owner", 0),
                    get_v(p, "scope"),
                    opt_val(p, "revision"),
                    &active,
                )
                .map(Value::String)
                .unwrap_or(Value::Null))
            }
            "delegation_task_candidates" => {
                let tasks = get_vec(p, "tasks");
                let keys = get_string_vec(p, "keys");
                let task_keys = opt_string_set(p, "task_keys");
                Ok(Value::Array(conversations_ext::delegation_task_candidates(
                    &tasks,
                    &keys,
                    task_keys.as_ref(),
                    req_str(p, "title"),
                    req_str(p, "assignment_id"),
                )))
            }
            "extract_last_evidence_ms" => Ok(conversations_ext::extract_last_evidence_ms(
                get_v(p, "row"),
                get_v(p, "attempt"),
                get_v(p, "turn"),
            )
            .map(Value::from)
            .unwrap_or(Value::Null)),
            "plan_progress_links" => {
                let tasks = get_vec(p, "tasks");
                let keys = get_string_vec(p, "keys");
                let records = get_vec(p, "records");
                Ok(conversations_ext::plan_progress_links(
                    &tasks,
                    &keys,
                    &records,
                    get_v(p, "work_evidence"),
                    opt_bool(p, "hydrate", true),
                ))
            }
            "format_worker_snapshot_row" => Ok(conversations_ext::format_worker_snapshot_row(
                req_str(p, "identity"),
                get_v(p, "view"),
            )),
            "format_worker_settlement_row" => Ok(conversations_ext::format_worker_settlement_row(
                req_str(p, "identity"),
                get_v(p, "view"),
            )),
            "finalize_worker_wait_summary" => {
                let rows = get_vec(p, "rows");
                let fresh = get_string_set(p, "fresh_ids");
                let named = get_string_set(p, "named_ids");
                Ok(conversations_ext::finalize_worker_wait_summary(
                    &rows,
                    &fresh,
                    &named,
                    req_str(p, "outcome"),
                    opt_bool(p, "is_loop", false),
                ))
            }
            other => Err(RpcError::value(format!(
                "unknown conversations_ext action: {other}"
            ))),
        }
    }

    fn op_turn_ops(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "prepare_create_turn_pair" => turn_ops::prepare_create_turn_pair(p),
            "classify_lifecycle_storage_error" => Ok(turn_ops::classify_lifecycle_storage_error(
                req_str(p, "op"),
                req_str(p, "code"),
                opt_bool(p, "is_command_reuse", false),
            )),
            "prepare_create_attempt" => turn_ops::prepare_create_attempt(p),
            "prepare_append_settled" => Ok(turn_ops::prepare_append_settled(p)),
            "prepare_commit_steer" => Ok(turn_ops::prepare_commit_steer(p)),
            "prepare_update_projection" => Ok(turn_ops::prepare_update_projection(p)),
            "prepare_turn_perception" => turn_ops::prepare_turn_perception(p),
            "prepare_delete_turns" => turn_ops::prepare_delete_turns(p),
            "delete_receipt_command_id" => Ok(Value::String(turn_ops::delete_receipt_command_id(
                req_str(p, "kind"),
                &get_string_vec(p, "identities"),
            ))),
            "prepare_read_events" => Ok(turn_ops::prepare_read_events(p)),
            "prepare_list_dispatchable" => turn_ops::prepare_list_dispatchable(p),
            "validate_turn_read" => turn_ops::validate_turn_read(p),
            "validate_attempt_read" => turn_ops::validate_attempt_read(p),
            "validate_turn_metadata_row" => turn_ops::validate_turn_metadata_row(p),
            "plan_lane_page" => turn_ops::plan_lane_page(p),
            "extract_branch_lane_ids" => Ok(json!(turn_ops::extract_branch_lane_ids(get_v(
                p,
                "projection"
            )))),
            "is_busy_lane_row" => Ok(Value::Bool(turn_ops::is_busy_lane_row(
                get_v(p, "row"),
                get_v(p, "attempt"),
            ))),
            "filter_light_projection" => Ok(turn_ops::filter_light_projection(get_v(
                p,
                "projection",
            ))),
            "check_list_turns_delta_eligible" => {
                Ok(turn_ops::check_list_turns_delta_eligible(p))
            }
            "plan_commit_round_file_changes" => Ok(turn_ops::plan_commit_round_file_changes(p)),
            "plan_abort_attempt" => Ok(turn_ops::plan_abort_attempt(p)),
            "build_synthetic_abort_task" => Ok(turn_ops::build_synthetic_abort_task(p)),
            "classify_record_event_error" => Ok(turn_ops::classify_record_event_error(p)),
            "plan_post_record_event" => turn_ops::plan_post_record_event(p),
            "build_background_command_ack" => Ok(turn_ops::build_background_command_ack(get_v(
                p, "receipt",
            ))),
            "validate_batch_entries" => turn_ops::validate_batch_entries(p),
            "classify_context_read_error" => Ok(Value::Bool(
                turn_ops::classify_context_read_error(req_str(p, "code"), req_str(p, "message")),
            )),
            "prepare_raw_context_messages" => Ok(Value::Array(
                turn_ops::prepare_raw_context_messages(&get_vec(p, "rows")),
            )),
            "plan_recover_step" => turn_ops::plan_recover_step(p),
            "validate_cleanup_count" => Ok(json!(turn_ops::validate_cleanup_count(get_v(
                p, "result"
            ))?)),
            "compute_retry_backoff" => Ok(turn_ops::compute_retry_backoff(p)),
            other => Err(RpcError::value(format!("unknown turn_ops action: {other}"))),
        }
    }

    fn op_mailbox_progress_ops(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "validate_mailbox_scope_settings" => Ok(Value::String(
                mailbox_progress_ops::validate_mailbox_scope_settings(p)?,
            )),
            "validate_task_identity" => mailbox_progress_ops::validate_task_identity(p),
            "resolve_locator_entry" => mailbox_progress_ops::resolve_locator_entry(p),
            "validate_sender_pointer" => mailbox_progress_ops::validate_sender_pointer(p),
            "plan_seal_segment" => mailbox_progress_ops::plan_seal_segment(p),
            "validate_claim_page" => mailbox_progress_ops::validate_claim_page(p),
            "claimed_ticket_segment" => {
                Ok(json!(mailbox_progress_ops::claimed_ticket_segment(p)?))
            }
            "plan_read_slices" => Ok(mailbox_progress_ops::plan_read_slices(p)),
            "filter_sealed_pending_positions" => Ok(json!(
                mailbox_progress_ops::filter_sealed_pending_positions(p)
            )),
            "validate_submit_same" => mailbox_progress_ops::validate_submit_same(p),
            "build_retraction_args" => Ok(mailbox_progress_ops::build_retraction_args(p)),
            "format_directory_rows" => Ok(Value::Array(
                mailbox_progress_ops::format_directory_rows(
                    &get_vec(p, "rows"),
                    opt_bool(p, "truncate_256", false),
                ),
            )),
            "format_page_view" => Ok(mailbox_progress_ops::format_page_view(p)),
            "build_wake_payload" => Ok(mailbox_progress_ops::build_wake_payload(p)),
            "validate_board_call_rules" => mailbox_progress_ops::validate_board_call_rules(p),
            "plan_check_blockers" => mailbox_progress_ops::plan_check_blockers(p),
            "validate_progress_head_integrity" => {
                mailbox_progress_ops::validate_progress_head_integrity(p)
            }
            "filter_board_for_coordinator" => {
                Ok(mailbox_progress_ops::filter_board_for_coordinator(p))
            }
            "plan_ensure_task" => Ok(mailbox_progress_ops::plan_ensure_task(p)),
            "classify_replaceable_blocker" => Ok(
                mailbox_progress_ops::classify_replaceable_blocker(get_v(p, "blocker")),
            ),
            "finalize_progress_read_state" => {
                Ok(mailbox_progress_ops::finalize_progress_read_state(p))
            }
            "filter_work_evidence_linked" => {
                Ok(mailbox_progress_ops::filter_work_evidence_linked(p))
            }
            "check_witness_observe" => Ok(mailbox_progress_ops::check_witness_observe(p)),
            "check_witness_verify" => Ok(json!(mailbox_progress_ops::check_witness_verify(p))),
            other => Err(RpcError::value(format!(
                "unknown mailbox_progress_ops action: {other}"
            ))),
        }
    }

    fn op_domain_batch2_ops(&self, p: &Value) -> Result<Value, RpcError> {
        match action(p)? {
            "fnmatch_glob" => Ok(Value::Bool(domain_batch2_ops::fnmatch_glob(
                req_str(p, "name"),
                req_str(p, "pattern"),
            ))),
            "build_work_item_start" => Ok(domain_batch2_ops::build_work_item_start(p)),
            "extract_changed_paths_raw" => {
                Ok(json!(domain_batch2_ops::extract_changed_paths_raw(p)))
            }
            "compose_settled_work_summary" => Ok(Value::String(
                domain_batch2_ops::compose_settled_work_summary(p),
            )),
            "build_checker_result" => Ok(domain_batch2_ops::build_checker_result(p)),
            "match_checker_globs" => Ok(Value::Array(domain_batch2_ops::match_checker_globs(p))),
            "build_narrative_command" => domain_batch2_ops::build_narrative_command(p),
            "build_integration_failure_narrative" => Ok(
                domain_batch2_ops::build_integration_failure_narrative(p),
            ),
            "extract_cancelled_recovery_candidates" => Ok(Value::Array(
                domain_batch2_ops::extract_cancelled_recovery_candidates(p),
            )),
            "validate_recovery_next_cursor" => {
                domain_batch2_ops::validate_recovery_next_cursor(p)
            }
            "build_coordination_public" => Ok(domain_batch2_ops::build_coordination_public(p)),
            "prepare_coordination_provision" => {
                domain_batch2_ops::prepare_coordination_provision(p)
            }
            "validate_worker_thinking_depth" => {
                domain_batch2_ops::validate_worker_thinking_depth(p)
            }
            "build_binding_receipt_command_id" => Ok(Value::String(
                domain_batch2_ops::build_binding_receipt_command_id(
                    req_str(p, "key"),
                    req_str(p, "command_id"),
                ),
            )),
            "validate_report_record_meta" => domain_batch2_ops::validate_report_record_meta(p),
            "validate_report_deliver_turn" => domain_batch2_ops::validate_report_deliver_turn(p),
            "validate_report_recovery_page" => {
                domain_batch2_ops::validate_report_recovery_page(p)
            }
            "slice_request_workers" => domain_batch2_ops::slice_request_workers(p),
            "build_running_workers_instruction" => Ok(Value::String(
                domain_batch2_ops::build_running_workers_instruction(p),
            )),
            "classify_wait_news_and_done" => {
                Ok(domain_batch2_ops::classify_wait_news_and_done(p))
            }
            "build_missing_assignment_refusal" => Ok(
                domain_batch2_ops::build_missing_assignment_refusal(req_str(p, "identity")),
            ),
            "render_continuation_sections" => Ok(Value::String(
                domain_batch2_ops::render_continuation_sections(p),
            )),
            "validate_control_session_args" => {
                domain_batch2_ops::validate_control_session_args(p)
            }
            "validate_control_session_fields" => {
                domain_batch2_ops::validate_control_session_fields(p)
            }
            "validate_control_session_attempt" => {
                domain_batch2_ops::validate_control_session_attempt(p)
            }
            "plan_hold_attempt" => domain_batch2_ops::plan_hold_attempt(p),
            "review_loop_prefix" => Ok(Value::String(domain_batch2_ops::review_loop_prefix(
                opt_i64(p, "owner", 0),
                req_str(p, "project"),
            ))),
            "validate_review_loop_record" => domain_batch2_ops::validate_review_loop_record(p),
            "filter_pending_review_loops" => Ok(Value::Array(
                domain_batch2_ops::filter_pending_review_loops(p),
            )),
            "validate_report_file_paths" => {
                Ok(json!(domain_batch2_ops::validate_report_file_paths(p)?))
            }
            "build_report_file_entry" => Ok(domain_batch2_ops::build_report_file_entry(p)),
            "parse_attachment_reference" => domain_batch2_ops::parse_attachment_reference(p),
            "format_attachment_record" => Ok(domain_batch2_ops::format_attachment_record(get_v(
                p, "ref_obj",
            ))),
            "collect_message_image_urls" => {
                Ok(json!(domain_batch2_ops::collect_message_image_urls(p)))
            }
            "validate_catalog_page_result" => domain_batch2_ops::validate_catalog_page_result(p),
            "validate_scan_bounded_args" => domain_batch2_ops::validate_scan_bounded_args(p),
            "find_timestamp_boundary" => Ok(domain_batch2_ops::find_timestamp_boundary(p)),
            "validate_catalog_query_init" => domain_batch2_ops::validate_catalog_query_init(p),
            "resolve_session_policy_plan" => {
                Ok(domain_batch2_ops::resolve_session_policy_plan(p))
            }
            "build_birth_row" => Ok(domain_batch2_ops::build_birth_row(p)),
            other => Err(RpcError::value(format!(
                "unknown domain_batch2_ops action: {other}"
            ))),
        }
    }
}

static NULL_VAL: Value = Value::Null;

fn action(p: &Value) -> Result<&str, RpcError> {
    p.get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("missing string 'action' in payload"))
}

fn get_v<'a>(p: &'a Value, key: &str) -> &'a Value {
    p.get(key).unwrap_or(&NULL_VAL)
}

fn opt_val<'a>(p: &'a Value, key: &str) -> Option<&'a Value> {
    match p.get(key) {
        Some(Value::Null) | None => None,
        Some(v) => Some(v),
    }
}

fn req_str<'a>(p: &'a Value, key: &str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_str<'a>(p: &'a Value, key: &str, default: &'a str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or(default)
}

fn opt_bool(p: &Value, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_i64(p: &Value, key: &str, default: i64) -> i64 {
    p.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_f64(p: &Value, key: &str, default: f64) -> f64 {
    p.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn opt_usize(p: &Value, key: &str, default: usize) -> usize {
    p.get(key)
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(default)
}

fn get_vec(p: &Value, key: &str) -> Vec<Value> {
    p.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn get_map(p: &Value, key: &str) -> Map<String, Value> {
    p.get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn get_string_vec(p: &Value, key: &str) -> Vec<String> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn get_string_set(p: &Value, key: &str) -> HashSet<String> {
    get_string_vec(p, key).into_iter().collect()
}

fn opt_string_set(p: &Value, key: &str) -> Option<HashSet<String>> {
    p.get(key).and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

fn get_string_map(p: &Value, key: &str) -> HashMap<String, String> {
    p.get(key)
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn opt_string_map(p: &Value, key: &str) -> Option<HashMap<String, String>> {
    p.get(key).and_then(Value::as_object).map(|obj| {
        obj.iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
            .collect()
    })
}

fn opt_value_map(p: &Value, key: &str) -> Option<HashMap<String, Value>> {
    p.get(key)
        .and_then(Value::as_object)
        .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
}

fn opt_i64_map(p: &Value, key: &str) -> Option<HashMap<String, i64>> {
    p.get(key).and_then(Value::as_object).map(|obj| {
        obj.iter()
            .filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n)))
            .collect()
    })
}

fn opt_i64_vec(p: &Value, key: &str) -> Option<Vec<i64>> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
}

fn get_i64_string_map(p: &Value, key: &str) -> HashMap<i64, String> {
    p.get(key)
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| {
                    let seq = k.parse::<i64>().ok()?;
                    let s = v.as_str()?;
                    Some((seq, s.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn get_string_pairs(p: &Value, key: &str) -> Vec<(String, String)> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    if pair.len() >= 2 {
                        Some((
                            pair[0].as_str().unwrap_or("").to_owned(),
                            pair[1].as_str().unwrap_or("").to_owned(),
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn opt_dispatched_map(p: &Value, key: &str) -> Option<HashMap<String, Vec<(String, String)>>> {
    p.get(key).and_then(Value::as_object).map(|obj| {
        obj.iter()
            .map(|(k, v)| {
                let pairs = v
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                let pair = item.as_array()?;
                                if pair.len() >= 2 {
                                    Some((
                                        pair[0].as_str().unwrap_or("").to_owned(),
                                        pair[1].as_str().unwrap_or("").to_owned(),
                                    ))
                                } else {
                                    None
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (k.clone(), pairs)
            })
            .collect()
    })
}
