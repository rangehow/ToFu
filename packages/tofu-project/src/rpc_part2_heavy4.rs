//! RPC op router extension for Wave 4B-3C (`delivery_verify_core.rs`).

use serde_json::{json, Value};

use crate::delivery_verify_core as dv;
use crate::error::{ProjectError, ProjectResult};

fn req_str<'a>(payload: &'a Value, key: &str) -> ProjectResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field '{key}'")))
}

fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_u64(payload: &Value, key: &str, default: u64) -> u64 {
    payload.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn opt_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn vec_strings(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn vec_values(payload: &Value, key: &str) -> Vec<Value> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[allow(clippy::redundant_closure_call)]
pub fn dispatch_heavy4_op(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    match op {
        // ── portable_sandbox.py ─────────────────────────────────────────────
        "ps_which" => Some((|| {
            Ok(dv::ps_which(
                req_str(payload, "binary")?,
                opt_str(payload, "path_env").unwrap_or(""),
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "ps_real_binary" => Some((|| {
            Ok(dv::ps_real_binary(
                req_str(payload, "name")?,
                opt_str(payload, "path_env").unwrap_or(""),
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "ps_ensure_shim_dir" => Some((|| {
            Ok(dv::ps_ensure_shim_dir(
                req_str(payload, "workspace")?,
                opt_str(payload, "path_env").unwrap_or(""),
            ))
        })()),
        "ps_prepare_env" => Some((|| {
            Ok(dv::ps_prepare_env(
                opt_str(payload, "existing_path").unwrap_or(""),
                req_str(payload, "workspace")?,
                opt_str(payload, "host_path").unwrap_or(""),
            ))
        })()),
        "ps_wrap_bwrap" => Some((|| {
            Ok(dv::ps_wrap_bwrap(
                req_str(payload, "full_command")?,
                req_str(payload, "workspace")?,
                opt_str(payload, "writable_cache_dir"),
                opt_u64(payload, "current_uid", 0) as u32,
            ))
        })()),

        // ── git_object_maintenance.py ───────────────────────────────────────
        "gom_parse_object_counts" => Some((|| {
            Ok(Value::Object(dv::gom_parse_object_counts(req_str(
                payload, "stdout",
            )?)))
        })()),
        "gom_format_counts" => Some((|| {
            Ok(Value::String(dv::gom_format_counts(
                req_str(payload, "label")?,
                payload.get("counts").unwrap_or(&Value::Null),
            )))
        })()),
        "gom_remove_unused_commit_graph" => Some((|| {
            Ok(json!(dv::gom_remove_unused_commit_graph(req_str(
                payload,
                "common_dir"
            )?)?))
        })()),
        "gom_format_report" => Some((|| {
            Ok(json!(dv::gom_format_report(
                payload.get("counts").unwrap_or(&Value::Null),
                opt_str(payload, "worktrees_stdout").unwrap_or(""),
                opt_str(payload, "prune_stdout").unwrap_or(""),
                opt_str(payload, "expiry").unwrap_or(""),
                opt_str(payload, "graph_status").unwrap_or(""),
                opt_bool(payload, "shallow", false),
            )))
        })()),
        "gom_read_record" => Some((|| {
            Ok(dv::gom_read_record(req_str(payload, "common_dir")?))
        })()),
        "gom_record_pass" => Some((|| {
            dv::gom_record_pass(
                req_str(payload, "common_dir")?,
                payload.get("after").unwrap_or(&Value::Null),
                opt_i64(payload, "expire_days", 1),
                opt_f64(payload, "now_s", 0.0),
                opt_u64(payload, "pid", 0) as u32,
            )?;
            Ok(Value::Bool(true))
        })()),
        "gom_due_reason" => Some((|| {
            Ok(Value::String(dv::gom_due_reason(
                payload.get("counts").unwrap_or(&Value::Null),
                payload.get("record").filter(|v| !v.is_null()),
                opt_i64(payload, "loose_limit", 0),
                opt_i64(payload, "pack_limit", 0),
                opt_f64(payload, "now_s", 0.0),
                opt_i64(payload, "min_expire_days", 1),
            )))
        })()),

        // ── git_inspection_execution.py ─────────────────────────────────────
        "gie_in_command_text" => Some((|| {
            let ranges: Vec<(usize, usize)> = payload
                .get("ranges")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|item| {
                            let arr = item.as_array()?;
                            Some((
                                arr.first()?.as_u64()? as usize,
                                arr.get(1)?.as_u64()? as usize,
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Bool(dv::gie_in_command_text(
                req_str(payload, "command")?,
                opt_u64(payload, "start", 0) as usize,
                opt_u64(payload, "end", 0) as usize,
                &ranges,
            )))
        })()),
        "gie_observes_index" => Some((|| {
            Ok(Value::Bool(dv::gie_observes_index(
                opt_str(payload, "subcommand").unwrap_or(""),
                &vec_strings(payload, "words"),
            )))
        })()),
        "gie_refreshes_despite_optional_locks" => Some((|| {
            Ok(Value::Bool(dv::gie_refreshes_despite_optional_locks(
                opt_str(payload, "subcommand").unwrap_or(""),
                &vec_strings(payload, "words"),
            )))
        })()),
        "gie_resolve_index_path" => Some((|| {
            Ok(dv::gie_resolve_index_path(
                req_str(payload, "cwd")?,
                opt_str(payload, "git_index_file"),
                opt_str(payload, "git_dir"),
                opt_str(payload, "checkout_root"),
            )?
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "gie_rewrite_segments" => Some((|| {
            Ok(Value::String(dv::gie_rewrite_segments(
                req_str(payload, "command")?,
                &vec_values(payload, "plans"),
            )))
        })()),

        // ── task_spares.py ──────────────────────────────────────────────────
        "ts_scratch_path" => Some((|| {
            Ok(dv::ts_scratch_path(
                req_str(payload, "checkout")?,
                &vec_strings(payload, "workspace_roots"),
                req_str(payload, "scratch_root")?,
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "ts_list_spares" => Some((|| {
            Ok(json!(dv::ts_list_spares(
                req_str(payload, "directory")?,
                opt_str(payload, "prefix").unwrap_or(".spare-"),
            )))
        })()),
        "ts_admin_dir" => Some((|| {
            Ok(dv::ts_admin_dir(req_str(payload, "checkout")?)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "ts_spare_head" => Some((|| {
            Ok(Value::String(dv::ts_spare_head(req_str(payload, "spare")?)))
        })()),
        "ts_sorted_spares_for_take" => Some((|| {
            Ok(json!(dv::ts_sorted_spares_for_take(
                req_str(payload, "directory")?,
                opt_str(payload, "prefix").unwrap_or(".spare-"),
                opt_str(payload, "revision").unwrap_or(""),
            )))
        })()),
        "ts_name_repository" => Some((|| {
            dv::ts_name_repository(
                req_str(payload, "directory")?,
                req_str(payload, "root")?,
                req_str(payload, "suffix")?,
            )?;
            Ok(Value::Bool(true))
        })()),
        "ts_discover_warm_roots" => Some((|| {
            Ok(Value::Array(dv::ts_discover_warm_roots(
                req_str(payload, "local_root")?,
                opt_str(payload, "marker_name").unwrap_or(".repository"),
            )))
        })()),
        "ts_canonical_root" => Some((|| {
            Ok(dv::ts_canonical_root(req_str(payload, "spare")?)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "ts_has_unfinished_op" => Some((|| {
            Ok(dv::ts_has_unfinished_op(
                req_str(payload, "checkout")?,
                &vec_strings(payload, "markers"),
            ))
        })()),
        "ts_all_spares_oldest_first" => Some((|| {
            Ok(dv::ts_all_spares_oldest_first(
                req_str(payload, "local_root")?,
                opt_str(payload, "prefix").unwrap_or(".spare-"),
            ))
        })()),

        // ── delivery.py ─────────────────────────────────────────────────────
        "del_disposable_evidence" => Some((|| {
            Ok(Value::Array(dv::del_disposable_evidence(&vec_values(
                payload, "rows",
            ))))
        })()),
        "del_generation_ops" => Some((|| {
            Ok(dv::del_generation_ops(
                payload.get("receipt").unwrap_or(&Value::Null),
                opt_str(payload, "executor_task_id").unwrap_or(""),
            ))
        })()),
        "del_canonical_delivery" => Some((|| {
            Ok(Value::Bool(dv::del_canonical_delivery(
                payload.get("origin").unwrap_or(&Value::Null),
            )))
        })()),
        "del_legacy_receipt_flags" => Some((|| {
            Ok(dv::del_legacy_receipt_flags(
                payload.get("receipt").unwrap_or(&Value::Null),
            ))
        })()),
        "del_retained_under_earlier_rule" => Some((|| {
            Ok(Value::Bool(dv::del_retained_under_earlier_rule(
                payload.get("row").unwrap_or(&Value::Null),
                req_str(payload, "reclamation_rule")?,
            )))
        })()),
        "del_record_terminal_decision" => Some((|| {
            Ok(dv::del_record_terminal_decision(
                payload.get("receipt").unwrap_or(&Value::Null),
                req_str(payload, "outcome")?,
                opt_str(payload, "executor_task_id").unwrap_or(""),
                req_str(payload, "restart_interrupted")?,
            ))
        })()),
        "del_settle_precheck" => Some((|| {
            Ok(dv::del_settle_precheck(
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("receipt").unwrap_or(&Value::Null),
            ))
        })()),
        "del_delivered_commit_fields" => Some((|| {
            Ok(dv::del_delivered_commit_fields(
                payload.get("row").unwrap_or(&Value::Null),
            ))
        })()),
        "del_turn_outcome" => Some((|| {
            Ok(Value::String(dv::del_turn_outcome(
                payload.get("attempt").unwrap_or(&Value::Null),
                payload.get("turn").unwrap_or(&Value::Null),
                req_str(payload, "restart_interrupted")?,
                &vec_strings(payload, "abort_reasons"),
            )))
        })()),
        "del_classify_exception" => Some((|| {
            Ok(dv::del_classify_exception(
                req_str(payload, "exc_str")?,
                opt_str(payload, "receipt_phase"),
            ))
        })()),
        "del_resume_row_plan" => Some((|| {
            Ok(Value::String(
                dv::del_resume_row_plan(
                    payload.get("row").unwrap_or(&Value::Null),
                    payload.get("before").unwrap_or(&Value::Null),
                )
                .to_owned(),
            ))
        })()),

        // ── task_delta_delivery.py ──────────────────────────────────────────
        "tdd_retired_placeholder_walk" => Some((|| {
            Ok(Value::Bool(dv::tdd_retired_placeholder_walk(
                req_str(payload, "workspace")?,
                &vec_strings(payload, "allowed_paths"),
            )?))
        })()),
        "tdd_parse_tree_entries" => Some((|| {
            Ok(Value::Object(dv::tdd_parse_tree_entries(req_str(
                payload,
                "ls_tree_stdout",
            )?)))
        })()),
        "tdd_parse_canonical_path_entries" => Some((|| {
            Ok(dv::tdd_parse_canonical_path_entries(
                req_str(payload, "ls_files_stdout")?,
                &vec_strings(payload, "wanted_paths"),
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "tdd_parse_held_since" => Some((|| {
            Ok(Value::Object(dv::tdd_parse_held_since(req_str(
                payload,
                "log_stdout",
            )?)))
        })()),
        "tdd_stageless_conflict_detail" => Some((|| {
            Ok(dv::tdd_stageless_conflict_detail(
                &vec_strings(payload, "pending"),
                payload.get("before").unwrap_or(&Value::Null),
                payload.get("current").unwrap_or(&Value::Null),
                payload.get("wanted").unwrap_or(&Value::Null),
                opt_str(payload, "numstat_stdout").unwrap_or(""),
            ))
        })()),
        "tdd_format_merge_conflict" => Some((|| {
            Ok(Value::String(dv::tdd_format_merge_conflict(
                &vec_strings(payload, "paths"),
                payload.get("causes").unwrap_or(&Value::Null),
                &vec_strings(payload, "output_family_paths"),
            )))
        })()),
        "tdd_delivered_without_publication" => Some((|| {
            Ok(dv::tdd_delivered_without_publication(
                opt_str(payload, "row_checkpoint"),
                payload.get("receipt").unwrap_or(&Value::Null),
                opt_str(payload, "head").unwrap_or(""),
                opt_bool(payload, "has_changed", false),
                opt_str(payload, "checkpoint").unwrap_or(""),
                opt_bool(payload, "reaches_checkpoint", false),
                opt_bool(payload, "reaches_target", false),
            ))
        })()),
        "tdd_held_conflict" => Some((|| {
            Ok(Value::Bool(dv::tdd_held_conflict(
                payload.get("receipt").unwrap_or(&Value::Null),
                opt_bool(payload, "landing", false),
            )))
        })()),
        "tdd_hold_identity" => Some((|| {
            Ok(Value::String(dv::tdd_hold_identity(
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("receipt").unwrap_or(&Value::Null),
            )))
        })()),
        "tdd_hold_observation_stats" => Some((|| {
            dv::tdd_hold_observation_stats(
                req_str(payload, "root")?,
                &vec_strings(payload, "paths"),
                &vec_strings(payload, "extra_files"),
                opt_i64(payload, "racy_from_ns", 0),
            )
        })()),
        "tdd_delivered_delta" => Some((|| {
            Ok(dv::tdd_delivered_delta(
                payload.get("row").unwrap_or(&Value::Null),
            ))
        })()),
        "tdd_delivery_commit_message" => Some((|| {
            Ok(Value::String(dv::tdd_delivery_commit_message(
                payload.get("row").unwrap_or(&Value::Null),
                opt_str(payload, "log_stdout").unwrap_or(""),
                req_str(payload, "checkpoint")?,
                req_str(payload, "assignment_key")?,
            )))
        })()),

        // ── landing_verification.py ─────────────────────────────────────────
        "lv_bridge_deps" => Some((|| {
            dv::lv_bridge_deps(req_str(payload, "top")?, req_str(payload, "root")?)?;
            Ok(Value::Bool(true))
        })()),
        "lv_execution_coverage" => Some((|| {
            let (col, exe) = dv::lv_execution_coverage(&vec_values(payload, "observations"));
            Ok(json!({
                "collected": col.into_iter().collect::<Vec<_>>(),
                "executed": exe.into_iter().collect::<Vec<_>>(),
            }))
        })()),
        "lv_failed_ids" => Some((|| {
            Ok(json!(dv::lv_failed_ids(
                req_str(payload, "output")?,
                &vec_values(payload, "observations"),
            )))
        })()),
        "lv_read_observations" => Some((|| {
            Ok(Value::Array(dv::lv_read_observations(req_str(
                payload,
                "directory",
            )?)))
        })()),
        "lv_tail" => Some((|| {
            Ok(Value::String(dv::lv_tail(
                req_str(payload, "output")?,
                opt_u64(payload, "max_lines", 60) as usize,
            )))
        })()),
        "lv_invalidate_bytecode" => Some((|| {
            dv::lv_invalidate_bytecode(
                req_str(payload, "root")?,
                &vec_strings(payload, "py_paths"),
            );
            Ok(Value::Bool(true))
        })()),
        "lv_native_engine_skip" => Some((|| {
            Ok(Value::Bool(dv::lv_native_engine_skip(req_str(
                payload, "reason",
            )?)))
        })()),
        "lv_native_engine_gap" => Some((|| {
            Ok(dv::lv_native_engine_gap(
                opt_str(payload, "unavailable").unwrap_or(""),
                &vec_values(payload, "observations"),
                &vec_strings(payload, "missing"),
            ))
        })()),
        "lv_missing_evidence" => Some((|| {
            Ok(Value::String(dv::lv_missing_evidence(
                &vec_strings(payload, "missing"),
                payload.get("native_gap").filter(|v| !v.is_null()),
                &vec_values(payload, "observations"),
            )))
        })()),
        "lv_record_batch_summary" => Some((|| {
            Ok(dv::lv_record_batch_summary(
                &vec_strings(payload, "chosen"),
                &vec_strings(payload, "recorded_tests"),
                &vec_strings(payload, "failed_recorded_tests"),
                opt_bool(payload, "run_usable", false),
                &vec_strings(payload, "run_failed"),
                opt_str(payload, "run_output").unwrap_or(""),
                &vec_values(payload, "observations"),
                opt_str(payload, "native_unavailable").unwrap_or(""),
                opt_str(payload, "record_error").unwrap_or(""),
            ))
        })()),
        "lv_record_pending_finalize" => Some((|| {
            Ok(Value::String(dv::lv_record_pending_finalize(
                &vec_strings(payload, "error_groups"),
                payload.get("native_gap").filter(|v| !v.is_null()),
            )))
        })()),
        "lv_group_pending_tests" => Some((|| {
            Ok(Value::Array(dv::lv_group_pending_tests(&vec_strings(
                payload, "pending",
            ))))
        })()),
        "lv_build_base_test_env" => Some((|| {
            Ok(dv::lv_build_base_test_env(
                payload.get("environ").unwrap_or(&Value::Null),
                req_str(payload, "target_python")?,
            ))
        })()),

        // ── verification.py ─────────────────────────────────────────────────
        "ver_plan_select" => Some((|| {
            Ok(dv::ver_plan_select(
                &vec_strings(payload, "selected"),
                payload.get("entries").unwrap_or(&Value::Null),
            ))
        })()),
        "ver_format_cli_output" => Some((|| {
            Ok(dv::ver_format_cli_output(
                payload.get("result").unwrap_or(&Value::Null),
                req_str(payload, "command")?,
            ))
        })()),

        // ── integration_radar.py ────────────────────────────────────────────
        "radar_find_checkout" => Some((|| {
            Ok(dv::radar_find_checkout(
                req_str(payload, "directory")?,
                opt_str(payload, "ceiling_env").unwrap_or(""),
            ))
        })()),
        "radar_known_paths_parse" => Some((|| {
            Ok(dv::radar_known_paths_parse(
                payload.get("data").unwrap_or(&Value::Null),
                req_str(payload, "checkout_root")?,
                opt_i64(payload, "schema_version", 1),
            ))
        })()),
        "radar_write_json_atomic" => Some((|| {
            dv::radar_write_json_atomic(
                req_str(payload, "path")?,
                payload.get("value").unwrap_or(&Value::Null),
                req_str(payload, "nonce")?,
            )?;
            Ok(Value::Bool(true))
        })()),
        "radar_format_landing_notice" => Some((|| {
            Ok(Value::String(dv::radar_format_landing_notice(
                req_str(payload, "branch")?,
                req_str(payload, "trunk")?,
                req_str(payload, "commit")?,
                req_str(payload, "subject")?,
                &vec_strings(payload, "live"),
                opt_bool(payload, "is_shared_checkout", false),
            )))
        })()),

        _ => crate::rpc_part2_heavy5::try_handle(op, payload),
    }
}
