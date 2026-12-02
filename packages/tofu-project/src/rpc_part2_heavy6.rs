//! RPC routing for Wave 4B-3C-3 (`deep_retire_part3`) ops.

use serde_json::{json, Map, Value};

use crate::deep_retire_part3 as p3;
use crate::error::{ProjectError, ProjectResult};

fn req_str<'a>(p: &'a Value, k: &str) -> ProjectResult<&'a str> {
    p.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field {k:?}")))
}

fn opt_str<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

fn opt_bool(p: &Value, k: &str, default: bool) -> bool {
    p.get(k).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_i64(p: &Value, k: &str, default: i64) -> i64 {
    p.get(k).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_usize(p: &Value, k: &str, default: usize) -> usize {
    p.get(k)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn opt_f64(p: &Value, k: &str, default: f64) -> f64 {
    p.get(k).and_then(Value::as_f64).unwrap_or(default)
}

fn vec_strings(p: &Value, k: &str) -> Vec<String> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn vec_values(p: &Value, k: &str) -> Vec<Value> {
    p.get(k)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn obj_map(p: &Value, k: &str) -> Map<String, Value> {
    p.get(k)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn dispatch_heavy6(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    let out: ProjectResult<Value> = match op {
        // ── config.py & scanner.py ──────────────────────────────────────────
        "cfg_project_global_state" => Ok(p3::cfg_project_global_state(
            payload.get("base_state").unwrap_or(&Value::Null),
            &obj_map(payload, "roots"),
            opt_usize(payload, "mods_count", 0),
        )),
        "cfg_collect_branch_paths" => Ok(json!(p3::cfg_collect_branch_paths(
            opt_str(payload, "primary"),
            &vec_values(payload, "extra_roots"),
        ))),
        "scan_normalize_extras" => Ok(json!(p3::scan_normalize_extras(
            req_str(payload, "abs_path").unwrap_or(""),
            &vec_strings(payload, "extra_paths"),
        ))),
        "scan_plan_set_project" => Ok(p3::scan_plan_set_project(
            req_str(payload, "abs_path").unwrap_or(""),
            &vec_strings(payload, "ro_set"),
            opt_str(payload, "old_path"),
            &obj_map(payload, "roots"),
            opt_i64(payload, "now_ms", 0),
        )),
        "scan_plan_add_root" => p3::scan_plan_add_root(
            req_str(payload, "abs_path").unwrap_or(""),
            opt_str(payload, "name"),
            opt_str(payload, "access").unwrap_or("rw"),
            opt_str(payload, "primary_path"),
            &obj_map(payload, "roots"),
        ),
        "scan_remove_root_check" => p3::scan_remove_root_check(
            req_str(payload, "name").unwrap_or(""),
            opt_str(payload, "primary_path"),
            &obj_map(payload, "roots"),
        )
        .map(Value::Bool),
        "scan_format_roots_info" => Ok(p3::scan_format_roots_info(
            &obj_map(payload, "roots"),
            opt_str(payload, "primary_path"),
        )),

        // ── tools.py ────────────────────────────────────────────────────────
        "tl_search_scope_label" => Ok(Value::String(p3::tl_search_scope_label(
            payload.get("spec").unwrap_or(&Value::Null),
        ))),
        "tl_cp_timeout" => Ok(json!(p3::tl_cp_timeout(
            payload.get("timeout_arg").unwrap_or(&Value::Null),
            payload.get("max_command_timeout").and_then(Value::as_i64),
            opt_f64(payload, "multiplier", 1.0),
        ))),
        "tl_format_read_files_invalid" => Ok(Value::String(p3::tl_format_read_files_invalid(
            &vec_values(payload, "invalid_specs"),
            opt_bool(payload, "all_invalid", false),
        ))),
        "tl_run_cmd_post_warnings" => Ok(p3::tl_run_cmd_post_warnings(
            opt_str(payload, "result").unwrap_or(""),
            opt_bool(payload, "missing_original", false),
            opt_usize(payload, "recorded_len", 0),
            opt_usize(payload, "changes_len", 0),
            &vec_values(payload, "recorded"),
        )),
        "tl_group_batch_specs" => Ok(Value::Array(p3::tl_group_batch_specs(
            &vec_values(payload, "specs"),
            opt_str(payload, "default_base").unwrap_or(""),
        ))),

        // ── write_tools/_ops.py & read_tools.py ─────────────────────────────
        "wt_write_file_error" => Ok(p3::wt_write_file_error(
            opt_str(payload, "kind").unwrap_or("generic"),
            opt_str(payload, "action").unwrap_or("write_file"),
            payload.get("rel_path").unwrap_or(&Value::Null),
            opt_str(payload, "base").unwrap_or(""),
            opt_str(payload, "target").unwrap_or(""),
            opt_str(payload, "detail").unwrap_or(""),
            opt_str(payload, "salvage_note").unwrap_or(""),
        )),
        "wt_batch_file_error_lines" => Ok(Value::Object(p3::wt_batch_file_error_lines(
            &vec_values(payload, "ops"),
            opt_str(payload, "mode").unwrap_or("apply_diffs"),
            opt_str(payload, "error_kind").unwrap_or("read-failed"),
            opt_str(payload, "detail").unwrap_or(""),
        ))),
        "rt_validate_batch_searches" => Ok(p3::rt_validate_batch_searches(
            payload.get("searches").unwrap_or(&Value::Null),
        )),
        "rt_format_binary_notice" => Ok(Value::String(p3::rt_format_binary_notice(
            opt_str(payload, "rel_path").unwrap_or(""),
            opt_str(payload, "size_str").unwrap_or(""),
            opt_str(payload, "video_hint").unwrap_or(""),
        ))),

        // ── modifications.py ────────────────────────────────────────────────
        "mod_build_record" => p3::mod_build_record(
            opt_str(payload, "base_path").unwrap_or(""),
            opt_str(payload, "mod_type").unwrap_or(""),
            opt_str(payload, "path").unwrap_or(""),
            opt_str(payload, "change_id"),
            opt_str(payload, "generated_id").unwrap_or(""),
            opt_f64(payload, "now_ts", 0.0),
            opt_str(payload, "conv_id"),
            opt_str(payload, "task_id"),
            opt_str(payload, "action"),
            opt_bool(payload, "has_original", false),
            &obj_map(payload, "conv_roots"),
            &obj_map(payload, "global_roots"),
            opt_bool(payload, "same_git_common_as_primary", false),
            opt_str(payload, "primary_root"),
        ),
        "mod_build_live_entry" => Ok(p3::mod_build_live_entry(
            payload.get("mod_row").unwrap_or(&Value::Null),
            opt_str(payload, "action"),
        )),

        // ── lanes / lane_cli / merge_queue / radar / branch_landing ─────────
        "ln_format_lane_row" => Ok(p3::ln_format_lane_row(
            opt_str(payload, "branch").unwrap_or(""),
            opt_str(payload, "checkout").unwrap_or(""),
            opt_str(payload, "counts_stdout").unwrap_or(""),
            opt_usize(payload, "uncommitted", 0),
            opt_str(payload, "saved").unwrap_or(""),
            opt_str(payload, "landing"),
        )),
        "lane_cli_env_ids" => Ok(p3::lane_cli_env_ids(&obj_map(payload, "environ"))),
        "lane_cli_format_green" => Ok(Value::String(p3::lane_cli_format_green(
            payload.get("payload").unwrap_or(&Value::Null),
            opt_bool(payload, "audit_mode", false),
            opt_bool(payload, "run_mode", false),
        ))),
        "mq_register_repo" => p3::mq_register_repo(
            opt_str(payload, "path").unwrap_or(""),
            opt_str(payload, "top").unwrap_or(""),
            opt_i64(payload, "version", 1),
        )
        .map(Value::Bool),
        "mq_registered_repos" => Ok(json!(p3::mq_registered_repos(
            opt_str(payload, "path").unwrap_or(""),
        ))),
        "radar_locate_rel" => Ok(json!(p3::radar_locate_rel(
            opt_str(payload, "parent_real").unwrap_or(""),
            opt_str(payload, "name").unwrap_or(""),
            opt_str(payload, "checkout_root").unwrap_or(""),
        ))),
        "radar_writer_of" => Ok(p3::radar_writer_of(
            payload.get("task").unwrap_or(&Value::Null),
        )),
        "bl_merge_conflict_advice" => {
            let paths_ovr = payload
                .get("paths_override")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect::<Vec<_>>()
                });
            Ok(p3::bl_merge_conflict_advice(
                opt_str(payload, "unmerged_stdout").unwrap_or(""),
                opt_str(payload, "merged_stdout").unwrap_or(""),
                opt_bool(payload, "all_generated", false),
                paths_ovr.as_deref(),
            ))
        }

        // ── delivery.py & task_delta_delivery.py ────────────────────────────
        "del_merge_task_metadata" => Ok(p3::del_merge_task_metadata(
            payload.get("task").unwrap_or(&Value::Null),
        )),
        "del_adoption_precheck" => Ok(p3::del_adoption_precheck(
            payload.get("receipt").unwrap_or(&Value::Null),
            opt_bool(payload, "captured_same", false),
            opt_str(payload, "branch").unwrap_or(""),
            opt_str(payload, "head").unwrap_or(""),
            opt_i64(payload, "dirty_total", 0),
            opt_bool(payload, "dirty_timed_out", false),
            opt_bool(payload, "is_ancestor", false),
            opt_bool(payload, "in_use", false),
        )),
        "tdd_validate_baseline_repair" => p3::tdd_validate_baseline_repair(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("receipt").unwrap_or(&Value::Null),
        ),
        "tdd_format_refusal_hold" => Ok(p3::tdd_format_refusal_hold(
            &vec_strings(payload, "changed"),
            opt_str(payload, "reason").unwrap_or(""),
            &vec_strings(payload, "paths"),
            opt_str(payload, "advice").unwrap_or(""),
        )),
        "tdd_check_admitted" => p3::tdd_check_admitted(
            payload.get("latest").unwrap_or(&Value::Null),
            payload.get("current").unwrap_or(&Value::Null),
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("repair").unwrap_or(&Value::Null),
        ),

        // ── project_dispatch/responsibilities.py ────────────────────────────
        "pd_resp_control_apply" => p3::pd_resp_control_apply(
            payload.get("body").unwrap_or(&Value::Null),
            opt_str(payload, "project").unwrap_or(""),
            payload.get("view").unwrap_or(&Value::Null),
            opt_str(payload, "state").unwrap_or(""),
        ),
        "pd_resp_check_child" => p3::pd_resp_check_child(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("occurrence").unwrap_or(&Value::Null),
            payload.get("child").unwrap_or(&Value::Null),
            opt_i64(payload, "owner", 0),
            opt_str(payload, "tenant").unwrap_or(""),
            opt_str(payload, "subject").unwrap_or(""),
        )
        .map(Value::Bool),
        "pd_resp_occurrence_update" => p3::pd_resp_occurrence_update(
            payload.get("view").unwrap_or(&Value::Null),
            opt_str(payload, "occurrence_id").unwrap_or(""),
            opt_str(payload, "status").unwrap_or(""),
            opt_str(payload, "assignment_id"),
        ),
        "pd_resp_parse_run_id" => Ok(json!(p3::pd_resp_parse_run_id(
            opt_str(payload, "occurrence_id").unwrap_or(""),
        ))),

        // ── project_dispatch/scope_changes.py ───────────────────────────────
        "pd_sc_validate_attempt" => p3::pd_sc_validate_attempt(
            payload.get("revocation").unwrap_or(&Value::Null),
            payload.get("attempt").unwrap_or(&Value::Null),
            opt_i64(payload, "owner", 0),
            opt_bool(payload, "owner_matches", false),
        )
        .map(Value::Bool),
        "pd_sc_cancel_precheck" => p3::pd_sc_cancel_precheck(
            payload.get("revocation").unwrap_or(&Value::Null),
            payload.get("status").unwrap_or(&Value::Null),
            &vec_strings(payload, "terminal_statuses"),
        ),
        "pd_sc_cancel_postcheck" => p3::pd_sc_cancel_postcheck(
            opt_str(payload, "attempt_id").unwrap_or(""),
            payload.get("response").unwrap_or(&Value::Null),
            payload.get("observed_status").unwrap_or(&Value::Null),
            &vec_strings(payload, "terminal_statuses"),
        ),
        "pd_sc_build_view" => Ok(p3::pd_sc_build_view(
            payload.get("change").unwrap_or(&Value::Null),
            &obj_map(payload, "evidence_by_recipient"),
        )),
        "pd_sc_notification_body" => Ok(p3::pd_sc_notification_body(
            payload.get("change").unwrap_or(&Value::Null),
        )),

        // ── project_dispatch/pending_wakes.py ───────────────────────────────
        "pd_wake_retain_entry" => Ok(p3::pd_wake_retain_entry(
            &obj_map(payload, "wakes"),
            opt_str(payload, "entry").unwrap_or(""),
            opt_str(payload, "kind").unwrap_or(""),
            opt_str(payload, "error_type").unwrap_or(""),
            opt_str(payload, "error_msg").unwrap_or(""),
            &obj_map(payload, "fields"),
            opt_i64(payload, "now_ms", 0),
        )),
        "pd_wake_plan_process" => {
            let due = payload.get("due").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            });
            Ok(p3::pd_wake_plan_process(
                &obj_map(payload, "entries"),
                due.as_deref(),
            ))
        }
        "pd_wake_validate_page" => p3::pd_wake_validate_page(
            payload.get("page").unwrap_or(&Value::Null),
            opt_str(payload, "cursor").unwrap_or(""),
            opt_usize(payload, "limit", 100),
        ),

        // ── project_dispatch/request_budget.py & recovery.py ────────────────
        "pd_budget_register_account" => p3::pd_budget_register_account(
            &vec_values(payload, "rows"),
            opt_str(payload, "identity").unwrap_or(""),
            payload.get("proposed").unwrap_or(&Value::Null),
            opt_str(payload, "task_id").unwrap_or(""),
            payload.get("account").unwrap_or(&Value::Null),
        ),
        "pd_rec_extract_settings_project" => Ok(json!(p3::pd_rec_extract_settings_project(
            payload.get("metadata").unwrap_or(&Value::Null),
            opt_bool(payload, "require_coordinator_source", false),
        ))),
        "pd_rec_validate_persisted_page" => p3::pd_rec_validate_persisted_page(
            payload.get("page").unwrap_or(&Value::Null),
            opt_str(payload, "cursor").unwrap_or(""),
        ),
        "pd_rec_latest_worker_assignment_id" => Ok(json!(p3::pd_rec_latest_worker_assignment_id(
            &vec_values(payload, "rows"),
            opt_str(payload, "conversation_id").unwrap_or(""),
        ))),

        // ── project_dispatch/repository.py & segmented.py ───────────────────
        "pd_repo_authorize_batch_precheck" => p3::pd_repo_authorize_batch_precheck(
            payload.get("value").unwrap_or(&Value::Null),
            opt_str(payload, "identity").unwrap_or(""),
            payload.get("manifest").unwrap_or(&Value::Null),
            &obj_map(payload, "granter"),
            &vec_strings(payload, "ids"),
            opt_usize(payload, "children_len", 0),
            opt_i64(payload, "storage_version", 1),
            opt_usize(payload, "max_batches", 100),
            opt_usize(payload, "max_assignments", 100),
            payload.get("deadline").and_then(Value::as_f64),
            opt_f64(payload, "created_at", 0.0),
        ),
        "pd_repo_authorize_request_selection" => Ok(p3::pd_repo_authorize_request_selection(
            opt_str(payload, "assignment_id").unwrap_or(""),
            payload.get("request").unwrap_or(&Value::Null),
        )),
        "pd_repo_validate_point_doc" => p3::pd_repo_validate_point_doc(
            opt_str(payload, "ident").unwrap_or(""),
            payload.get("document").unwrap_or(&Value::Null),
        ),
        "pd_repo_check_bind_execution" => p3::pd_repo_check_bind_execution(
            payload.get("assignment").unwrap_or(&Value::Null),
            payload.get("admission").unwrap_or(&Value::Null),
            payload.get("actual_admission").unwrap_or(&Value::Null),
            &obj_map(payload, "association"),
            opt_str(payload, "source"),
            &vec_values(payload, "all_assignments"),
        ),
        "pd_seg_check_legacy" => p3::pd_seg_check_legacy(
            payload.get("value").unwrap_or(&Value::Null),
            payload.get("binding").unwrap_or(&Value::Null),
            opt_str(payload, "format_tag").unwrap_or(""),
        ),
        "pd_seg_validate_budget_index_page" => p3::pd_seg_validate_budget_index_page(
            payload.get("page").unwrap_or(&Value::Null),
            opt_str(payload, "repo_key").unwrap_or(""),
            opt_str(payload, "prefix").unwrap_or(""),
            opt_usize(payload, "max_rows", 100),
        )
        .map(Value::Array),
        "pd_seg_validate_doc_envelope" => p3::pd_seg_validate_doc_envelope(
            opt_str(payload, "ident").unwrap_or(""),
            opt_str(payload, "expected_id").unwrap_or(""),
            payload.get("envelope").unwrap_or(&Value::Null),
            payload.get("expected_seq").and_then(Value::as_i64),
            opt_str(payload, "err_msg").unwrap_or("Invalid dispatch document"),
        ),
        "pd_seg_index_check_fields" => Ok(Value::Bool(p3::pd_seg_index_check_fields(
            payload.get("record").unwrap_or(&Value::Null),
            opt_str(payload, "budget"),
            opt_str(payload, "source"),
        ))),

        _ => return crate::rpc_part2_heavy7::dispatch_heavy7(op, payload),
    };
    Some(out)
}
