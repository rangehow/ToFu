//! Wave 4B-3 RPC router (chained from `rpc_part2_heavy2.rs`).
//!
//! Routes high-density ops for `read_tools.py`, `write_tools/_ops.py`,
//! `tools.py`, and subsequent Wave 4B-3 modules.

use serde_json::{json, Map, Value};

use crate::error::{ProjectError, ProjectResult};
use crate::modifications_cmd_core;
use crate::read_write_tools_core;

fn req_str<'a>(p: &'a Value, key: &str) -> ProjectResult<&'a str> {
    p.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field '{key}'")))
}

fn opt_str<'a>(p: &'a Value, key: &str) -> Option<&'a str> {
    p.get(key).and_then(Value::as_str)
}

fn opt_bool(p: &Value, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_i64(p: &Value, key: &str, default: i64) -> i64 {
    p.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_u64(p: &Value, key: &str, default: u64) -> u64 {
    p.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn opt_f64(p: &Value, key: &str, default: f64) -> f64 {
    p.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn vec_strings(p: &Value, key: &str) -> Vec<String> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn vec_values(p: &Value, key: &str) -> Vec<Value> {
    p.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn map_values(p: &Value, key: &str) -> Map<String, Value> {
    p.get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

#[allow(clippy::redundant_closure_call)]
pub fn dispatch_heavy3(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    match op {
        // ── read_tools ──────────────────────────────────────────────────────
        "rt_render_list_dir" => Some((|| {
            Ok(Value::String(read_write_tools_core::rt_render_list_dir(
                opt_str(payload, "rel_path").unwrap_or("."),
                &vec_values(payload, "entries"),
                opt_bool(payload, "truncated", false),
                opt_i64(payload, "scanned", 0),
                opt_u64(payload, "char_limit", 64_000) as usize,
                opt_bool(payload, "shell_compatible", false),
                opt_bool(payload, "is_root", false),
                payload.get("project_summary").filter(|v| !v.is_null()),
                &vec_strings(payload, "binary_exts"),
            )))
        })()),
        "rt_validate_line_range" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::rt_validate_line_range(
                    opt_str(payload, "path").unwrap_or(""),
                    payload.get("start_line").unwrap_or(&Value::Null),
                    payload.get("end_line").unwrap_or(&Value::Null),
                ),
            ))
        })()),
        "rt_binary_sniff" => Some((|| {
            Ok(Value::Bool(read_write_tools_core::rt_binary_sniff(
                req_str(payload, "head_b64")?,
            )?))
        })()),
        "rt_slice_text_lines" => Some((|| {
            Ok(read_write_tools_core::rt_slice_text_lines(
                req_str(payload, "mode")?,
                req_str(payload, "text")?,
                opt_str(payload, "display_name").unwrap_or(""),
                payload.get("start_line").and_then(Value::as_i64),
                payload.get("end_line").and_then(Value::as_i64),
                opt_u64(payload, "size_bytes", 0),
                opt_str(payload, "ext").unwrap_or(""),
                opt_str(payload, "page_part").unwrap_or(""),
                opt_u64(payload, "max_chars", 60_000) as usize,
                opt_str(payload, "ref_id").unwrap_or(""),
            ))
        })()),
        "rt_normalize_read_specs" => Some((|| {
            Ok(read_write_tools_core::rt_normalize_read_specs(&vec_values(
                payload, "reads",
            )))
        })()),
        "rt_chunk_paths" => Some((|| {
            Ok(json!(read_write_tools_core::rt_chunk_paths(
                &vec_strings(payload, "paths"),
                opt_u64(payload, "byte_budget", 512 * 1024) as usize,
                opt_u64(payload, "count_budget", 1500) as usize,
            )))
        })()),
        "rt_pick_index_profile" => Some((|| {
            let (jobs, cap) = read_write_tools_core::rt_pick_index_profile(
                opt_f64(payload, "probe_dt", 0.0),
                opt_f64(payload, "probe_fast_s", 0.25),
                opt_u64(payload, "total_bytes", 0),
                opt_u64(payload, "content_bytes", 20 * 1024 * 1024),
            );
            Ok(json!([jobs, cap]))
        })()),
        "rt_parse_count_lines" => Some((|| {
            Ok(read_write_tools_core::rt_parse_count_lines(
                opt_str(payload, "stdout").unwrap_or(""),
            ))
        })()),
        "rt_canonicalize_find_pattern" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::rt_canonicalize_find_pattern(req_str(payload, "pattern")?),
            ))
        })()),
        "rt_build_fd_cmd" => Some((|| {
            Ok(json!(read_write_tools_core::rt_build_fd_cmd(
                req_str(payload, "fd_bin")?,
                req_str(payload, "target")?,
                opt_str(payload, "base").unwrap_or(""),
                req_str(payload, "pattern")?,
                opt_u64(payload, "cap", 101) as usize,
                opt_bool(payload, "case_sensitive", false),
                opt_bool(payload, "respect_project_ignores", true),
                &vec_strings(payload, "ignore_dirs"),
            )))
        })()),
        "rt_parse_fd_output" => Some((|| {
            Ok(Value::Array(read_write_tools_core::rt_parse_fd_output(
                opt_str(payload, "stdout").unwrap_or(""),
                req_str(payload, "target")?,
                req_str(payload, "base")?,
                opt_u64(payload, "cap", 101) as usize,
            )))
        })()),
        "rt_render_find_results" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::rt_render_find_results(
                    req_str(payload, "pattern")?,
                    opt_str(payload, "rel_path"),
                    &vec_values(payload, "matches"),
                    opt_u64(payload, "cap", 100) as usize,
                    opt_bool(payload, "shell_output", false),
                ),
            ))
        })()),

        // ── write_tools/_ops ────────────────────────────────────────────────
        "wt_salvage_failed_content" => Some((|| {
            Ok(read_write_tools_core::wt_salvage_failed_content(
                opt_str(payload, "content").unwrap_or(""),
                opt_str(payload, "rel_path").unwrap_or(""),
                req_str(payload, "root")?,
                opt_u64(payload, "max_bytes", 8 * 1024 * 1024) as usize,
                opt_f64(payload, "ttl_sec", 86400.0),
                opt_u64(payload, "max_files", 100) as usize,
                opt_bool(payload, "sweep_only", false),
            ))
        })()),
        "wt_dedupe_target" => Some((|| {
            Ok(Value::String(read_write_tools_core::wt_dedupe_target(
                req_str(payload, "target")?,
                opt_i64(payload, "now_ms", 0),
            )))
        })()),
        "wt_check_upload_inside_roots" => Some((|| {
            Ok(Value::Bool(
                read_write_tools_core::wt_check_upload_inside_roots(
                    req_str(payload, "abs_path")?,
                    &vec_strings(payload, "roots"),
                ),
            ))
        })()),
        "wt_diff_result_dict" => Some((|| {
            Ok(read_write_tools_core::wt_diff_result_dict(
                req_str(payload, "rel_path")?,
                payload.get("comp").unwrap_or(&Value::Null),
                opt_str(payload, "description").unwrap_or(""),
                opt_str(payload, "guard").unwrap_or(""),
            ))
        })()),
        "wt_format_apply_diffs_report" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::wt_format_apply_diffs_report(
                    opt_u64(payload, "total", 0) as usize,
                    opt_bool(payload, "blocked", false),
                    &map_values(payload, "pre_strings"),
                    &vec_values(payload, "outcomes"),
                ),
            ))
        })()),
        "wt_format_edit_file_report" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::wt_format_edit_file_report(
                    opt_u64(payload, "total", 0) as usize,
                    opt_bool(payload, "rejected", false),
                    &map_values(payload, "pre_strings"),
                    &vec_values(payload, "outcomes"),
                    &map_values(payload, "warnings"),
                ),
            ))
        })()),

        // ── tools.py ────────────────────────────────────────────────────────
        "tl_create_directory" => Some((|| {
            Ok(read_write_tools_core::tl_create_directory(
                opt_str(payload, "abs_parent").unwrap_or(""),
                opt_str(payload, "name").unwrap_or(""),
                opt_bool(payload, "is_forbidden", false),
            ))
        })()),
        "tl_delete_directory" => Some((|| {
            Ok(read_write_tools_core::tl_delete_directory(
                opt_str(payload, "abs_path").unwrap_or(""),
                opt_bool(payload, "is_forbidden", false),
                &vec_strings(payload, "active_roots"),
                opt_str(payload, "trash_dir").unwrap_or(".tofu_trash"),
                opt_i64(payload, "now_ms", 0),
            ))
        })()),
        "tl_edits_not_array_msg" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::tl_edits_not_array_msg(
                    req_str(payload, "tool_name")?,
                    opt_bool(payload, "is_str", false),
                    req_str(payload, "shape")?,
                ),
            ))
        })()),
        "tl_prepare_read_files_args" => Some((|| {
            Ok(read_write_tools_core::tl_prepare_read_files_args(
                payload.get("fn_args").unwrap_or(&Value::Null),
            ))
        })()),
        "tl_format_write_file_result" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::tl_format_write_file_result(
                    payload.get("result").unwrap_or(&Value::Null),
                    &map_values(payload, "conv_roots"),
                ),
            ))
        })()),
        "tl_format_apply_diff_result" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::tl_format_apply_diff_result(
                    payload.get("result").unwrap_or(&Value::Null),
                ),
            ))
        })()),
        "tl_fast_path_command_result" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::tl_fast_path_command_result(
                    opt_str(payload, "command").unwrap_or(""),
                    opt_str(payload, "output").unwrap_or(""),
                ),
            ))
        })()),
        "tl_apply_find_tail" => Some((|| {
            Ok(read_write_tools_core::tl_apply_find_tail(
                &vec_strings(payload, "entries"),
                opt_bool(payload, "exhausted", false),
                &vec_values(payload, "tail"),
                opt_u64(payload, "cap", 500) as usize,
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "tl_readonly_refusal" => Some((|| {
            Ok(read_write_tools_core::tl_readonly_refusal(
                req_str(payload, "verdict")?,
                opt_str(payload, "cwd").unwrap_or(""),
                opt_str(payload, "directory").unwrap_or(""),
                opt_bool(payload, "writable_start", false),
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "tl_insert_tracking_warning" => Some((|| {
            Ok(Value::String(
                read_write_tools_core::tl_insert_tracking_warning(
                    req_str(payload, "result")?,
                    req_str(payload, "warn")?,
                ),
            ))
        })()),
        "tl_command_env_root" => Some((|| {
            Ok(Value::String(read_write_tools_core::tl_command_env_root(
                req_str(payload, "cwd")?,
                &vec_strings(payload, "candidates"),
            )))
        })()),

        // ── modifications.py ────────────────────────────────────────────────
        "mc_validate_records" => Some((|| {
            modifications_cmd_core::mc_validate_records(&vec_values(payload, "records"))?;
            Ok(Value::Bool(true))
        })()),
        "mc_parse_log_records" => Some((|| {
            Ok(Value::Array(modifications_cmd_core::mc_parse_log_records(
                req_str(payload, "raw_b64")?,
            )?))
        })()),
        "mc_clean_stale_tmp" => Some((|| {
            Ok(json!(modifications_cmd_core::mc_clean_stale_tmp(
                req_str(payload, "session_dir")?,
                req_str(payload, "records_dir")?,
                opt_f64(payload, "now_s", 0.0),
                opt_f64(payload, "min_age_s", 60.0),
            )))
        })()),
        "mc_read_index_file" => Some((|| {
            modifications_cmd_core::mc_read_index_file(
                req_str(payload, "index_path")?,
                opt_str(payload, "raw_b64"),
            )
        })()),
        "mc_locate_index" => Some((|| {
            modifications_cmd_core::mc_locate_index(req_str(payload, "index_path")?)
        })()),
        "mc_located_rows" => Some((|| {
            let ranges: Vec<usize> = payload
                .get("ranges")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_u64)
                        .map(|n| n as usize)
                        .collect()
                })
                .unwrap_or_default();
            modifications_cmd_core::mc_located_rows(
                req_str(payload, "index_path")?,
                payload.get("expected_identity").unwrap_or(&Value::Null),
                &ranges,
            )
        })()),
        "mc_extends_oversized" => Some((|| {
            Ok(Value::Bool(modifications_cmd_core::mc_extends_oversized(
                payload.get("memo_before").filter(|v| !v.is_null()),
                payload.get("memo_limit").and_then(Value::as_i64),
                payload.get("identity").unwrap_or(&Value::Null),
                opt_i64(payload, "limit", 0),
            )))
        })()),
        "mc_resolve_undo_target" => Some((|| {
            Ok(Value::String(
                modifications_cmd_core::mc_resolve_undo_target(
                    req_str(payload, "base_path")?,
                    payload.get("modification").unwrap_or(&Value::Null),
                )?,
            ))
        })()),
        "mc_task_modification_paths" => Some((|| {
            Ok(Value::Array(
                modifications_cmd_core::mc_task_modification_paths(
                    &vec_values(payload, "rows"),
                    opt_str(payload, "base_path").unwrap_or(""),
                    opt_str(payload, "task_id").unwrap_or(""),
                    opt_u64(payload, "limit", 0) as usize,
                    &vec_values(payload, "exclude"),
                ),
            ))
        })()),
        "mc_task_output_fingerprints" => Some((|| {
            Ok(Value::Object(
                modifications_cmd_core::mc_task_output_fingerprints(
                    &vec_values(payload, "rows"),
                    opt_str(payload, "base_path").unwrap_or(""),
                    opt_str(payload, "task_id").unwrap_or(""),
                    opt_str(payload, "conv_id").unwrap_or(""),
                    &vec_strings(payload, "paths"),
                ),
            ))
        })()),
        "mc_resolve_base_path_scan" => Some((|| {
            Ok(modifications_cmd_core::mc_resolve_base_path_scan(
                req_str(payload, "sessions_dir")?,
                opt_str(payload, "task_id"),
                opt_str(payload, "conv_id"),
            ))
        })()),
        "mc_redo_result_shape" => Some((|| {
            Ok(modifications_cmd_core::mc_redo_result_shape(
                req_str(payload, "task_id")?,
                payload.get("result").unwrap_or(&Value::Null),
            ))
        })()),

        // ── run_command.py ──────────────────────────────────────────────────
        "rc_is_child_reading_stdin" => Some((|| {
            let pids: Vec<i64> = payload
                .get("pids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            Ok(modifications_cmd_core::rc_is_child_reading_stdin(
                &pids,
                opt_u64(payload, "stdin_pipe_ino", 0),
                &vec_strings(payload, "non_interactive"),
            ))
        })()),
        "rc_pop_cmd_interrupt" => Some((|| {
            Ok(modifications_cmd_core::rc_pop_cmd_interrupt(
                payload.get("intr").unwrap_or(&Value::Null),
                payload.get("proc_pid").and_then(Value::as_i64),
            ))
        })()),
        "rc_sanitize_cmd_env_base" => Some((|| {
            Ok(Value::Object(
                modifications_cmd_core::rc_sanitize_cmd_env_base(
                    &map_values(payload, "env"),
                    &vec_strings(payload, "strip_credential_vars"),
                    opt_bool(payload, "allow_global_pip", false),
                    opt_bool(payload, "is_posix", true),
                    opt_str(payload, "conv_id"),
                    opt_str(payload, "task_id"),
                    opt_str(payload, "owner_user_id"),
                    opt_str(payload, "root"),
                    opt_str(payload, "cwd"),
                    opt_str(payload, "managed_workspaces_base"),
                    opt_bool(payload, "restricted", false),
                ),
            ))
        })()),
        "rc_find_project_venv" => Some((|| {
            modifications_cmd_core::rc_find_project_venv(
                req_str(payload, "cwd")?,
                req_str(payload, "root")?,
                opt_str(payload, "venv_start"),
                opt_bool(payload, "restricted", false),
                opt_str(payload, "existing_path").unwrap_or(""),
            )
        })()),

        // ── journal_locks.py ────────────────────────────────────────────────
        "jl_path_key" => Some((|| {
            Ok(Value::String(modifications_cmd_core::jl_path_key(req_str(
                payload, "path",
            )?)))
        })()),
        "jl_describe_holder" => Some((|| {
            Ok(Value::String(modifications_cmd_core::jl_describe_holder(
                payload.get("evidence").unwrap_or(&Value::Null),
                opt_f64(payload, "now_wall", 0.0),
                payload.get("own_task"),
            )))
        })()),
        "jl_busy_message" => Some((|| {
            Ok(Value::String(modifications_cmd_core::jl_busy_message(
                opt_f64(payload, "waited_seconds", 0.0),
                req_str(payload, "session_dir")?,
                req_str(payload, "subject")?,
                &vec_strings(payload, "holders"),
            )))
        })()),
        "jl_next_key" => Some((|| {
            Ok(modifications_cmd_core::jl_next_key(
                payload.get("state").unwrap_or(&Value::Null),
                opt_i64(payload, "now_ns", 0),
            ))
        })()),

        _ => crate::rpc_part2_heavy4::dispatch_heavy4_op(op, payload),
    }
}
