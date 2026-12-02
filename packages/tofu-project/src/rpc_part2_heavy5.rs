//! RPC dispatcher for Wave 4B-3C-2 deep retirement operations across
//! `lib/project_mod/` and `lib/project_dispatch/`.

use serde_json::{json, Map, Value};

use crate::deep_retire_core as dr;
use crate::error::{ProjectError, ProjectResult};

fn req_str<'a>(p: &'a Value, k: &str) -> ProjectResult<&'a str> {
    p.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field '{k}'")))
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

fn opt_f64(p: &Value, k: &str, default: f64) -> f64 {
    p.get(k).and_then(Value::as_f64).unwrap_or(default)
}

fn opt_usize(p: &Value, k: &str, default: usize) -> usize {
    p.get(k)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn vec_strings(p: &Value, k: &str) -> Vec<String> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn vec_i64(p: &Value, k: &str) -> Vec<i64> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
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

pub fn try_handle(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    match dispatch_inner(op, payload) {
        Ok(Some(v)) => Some(Ok(v)),
        Ok(None) => None,
        Err(e) => Some(Err(e)),
    }
}

fn dispatch_inner(op: &str, payload: &Value) -> ProjectResult<Option<Value>> {
    let val = match op {
        // ── python_unavailable.py ───────────────────────────────────────────
        "pu_block_unavailable_python" => Value::String(dr::pu_block_unavailable_python(
            req_str(payload, "path_env")?,
            req_str(payload, "cache_root")?,
            opt_bool(payload, "is_nt", false),
        )?),

        // ── proxy_connect.py ────────────────────────────────────────────────
        "pc_bounded_timeout" => json!(dr::pc_bounded_timeout(
            payload.get("value").unwrap_or(&Value::Null),
            opt_f64(payload, "default", 3.0),
        )),
        "pc_target_authority" => dr::pc_target_authority(
            opt_str(payload, "host").unwrap_or(""),
            payload.get("port").unwrap_or(&Value::Null),
        ),
        "pc_build_connect_request" => dr::pc_build_connect_request(
            opt_str(payload, "proxy_url").unwrap_or(""),
            opt_str(payload, "target_host").unwrap_or(""),
            payload.get("target_port").unwrap_or(&Value::Null),
        ),
        "pc_parse_connect_status" => {
            dr::pc_parse_connect_status(opt_str(payload, "first_line").unwrap_or(""))
        }

        // ── effect_reconciliation.py ────────────────────────────────────────
        "er_reference_for" => dr::er_reference_for(payload.get("record").unwrap_or(&Value::Null))?,
        "er_matches" => Value::Bool(dr::er_matches(
            payload.get("record").unwrap_or(&Value::Null),
            payload.get("reference").unwrap_or(&Value::Null),
            payload.get("conversation_id").unwrap_or(&Value::Null),
            opt_bool(payload, "committed", false),
        )),
        "er_classify_verdict" => {
            let (a, b) = dr::er_classify_verdict(opt_str(payload, "status").unwrap_or(""));
            json!([a, b])
        }

        // ── workspace_runtime.py ────────────────────────────────────────────
        "wr_includes_system_site_packages" => Value::Bool(dr::wr_includes_system_site_packages(
            req_str(payload, "env_path")?,
        )?),
        "wr_align_system_site_packages" => Value::Bool(dr::wr_align_system_site_packages(
            req_str(payload, "source_env")?,
            req_str(payload, "task_env")?,
            req_str(payload, "pth_name")?,
        )?),
        "wr_link_node_modules" => Value::Bool(dr::wr_link_node_modules(
            req_str(payload, "source_root")?,
            req_str(payload, "task_root")?,
            &vec_strings(payload, "cache_dirs"),
        )?),

        // ── activity_supervised_process.py ──────────────────────────────────
        "asp_procfs_activity" => Value::Array(dr::asp_procfs_activity(&vec_i64(payload, "pids"))),

        // ── verification_dependencies.py ────────────────────────────────────
        "vd_fixture_scopes" => json!(dr::vd_fixture_scopes(req_str(payload, "path")?)),
        "vd_valid_nodes" => Value::Bool(dr::vd_valid_nodes(
            payload.get("entry").unwrap_or(&Value::Null),
        )),
        "vd_expand_importers" => json!(dr::vd_expand_importers(
            payload.get("entries").unwrap_or(&Value::Null),
            &vec_strings(payload, "changed"),
            opt_str(payload, "unknown_plugin"),
        )),

        // ── green_spine.py & frontend_refresh.py ────────────────────────────
        "gs_revert_repair_text" => Value::String(dr::gs_revert_repair_text(
            payload.get("culprit").unwrap_or(&Value::Null),
            &vec_strings(payload, "failing_nodeids"),
            opt_str(payload, "evidence").unwrap_or(""),
            opt_bool(payload, "reverted", false),
            opt_str(payload, "revert_commit").unwrap_or(""),
            opt_str(payload, "repair_branch").unwrap_or(""),
            &vec_strings(payload, "conflict_paths"),
        )),
        "gs_repair_command_id" => Value::String(dr::gs_repair_command_id(
            req_str(payload, "top")?,
            opt_str(payload, "culprit_sha").unwrap_or(""),
            opt_str(payload, "revert_commit").unwrap_or(""),
        )),
        "gs_should_resume_repo" => Value::Bool(dr::gs_should_resume_repo(
            payload.get("snap").unwrap_or(&Value::Null),
        )),
        "fr_changed_authoring_inputs" => json!(dr::fr_changed_authoring_inputs(
            req_str(payload, "checkout")?,
            &vec_strings(payload, "paths"),
        )),

        // ── tools.py ────────────────────────────────────────────────────────
        "tl_browse_directory" => dr::tl_browse_directory(
            req_str(payload, "abs_path")?,
            opt_bool(payload, "show_hidden", false),
            opt_usize(payload, "max_entries", 5000),
            opt_usize(payload, "max_dirs", 200),
            opt_usize(payload, "response_bytes_limit", 128 * 1024),
            opt_usize(payload, "detail_dirs", 32),
            opt_usize(payload, "detail_entries", 2000),
            &vec_strings(payload, "code_exts"),
        ),
        "tl_browse_filter_entries" => dr::tl_browse_filter_entries(
            req_str(payload, "abs_path")?,
            &vec_values(payload, "entries"),
            opt_bool(payload, "initial_truncated", false),
            opt_bool(payload, "show_hidden", false),
            opt_usize(payload, "max_entries", 5000),
            opt_usize(payload, "max_dirs", 200),
            opt_usize(payload, "response_bytes_limit", 128 * 1024),
            opt_usize(payload, "detail_dirs", 32),
        ),
        "tl_browse_finalize" => dr::tl_browse_finalize(
            req_str(payload, "abs_path")?,
            &vec_values(payload, "dirs"),
            &obj_map(payload, "child_scans"),
            opt_usize(payload, "files_count", 0),
            opt_bool(payload, "show_hidden", false),
            opt_bool(payload, "truncated", false),
            opt_usize(payload, "scanned_entries", 0),
            &vec_strings(payload, "code_exts"),
        ),
        "tl_scoped_read_render" => Value::String(dr::tl_scoped_read_render(
            req_str(payload, "path")?,
            req_str(payload, "text")?,
            payload.get("start_line").and_then(Value::as_i64),
            payload.get("end_line").and_then(Value::as_i64),
            opt_bool(payload, "has_range", false),
        )?),
        "tl_scoped_edit_report" => Value::String(dr::tl_scoped_edit_report(
            opt_usize(payload, "total", 0),
            opt_usize(payload, "ok", 0),
            opt_usize(payload, "skipped", 0),
            opt_bool(payload, "rejected", false),
            &obj_map(payload, "strings"),
        )),
        "tl_matching_invalidate_roots" => json!(dr::tl_matching_invalidate_roots(
            req_str(payload, "cwd")?,
            &vec_strings(payload, "candidates"),
        )),

        // ── run_command.py ──────────────────────────────────────────────────
        "rc_resolve_timeout" => json!(dr::rc_resolve_timeout(
            payload.get("timeout").unwrap_or(&Value::Null),
            payload.get("max_command_timeout").and_then(Value::as_i64),
        )),
        "rc_format_scan_guard_refusal" => Value::String(dr::rc_format_scan_guard_refusal(req_str(
            payload,
            "scan_target",
        )?)),
        "rc_format_grep_guard_refusal" => Value::String(dr::rc_format_grep_guard_refusal(
            req_str(payload, "gseg")?,
            opt_str(payload, "refusal_reason"),
        )),

        // ── write_tools/_ops.py ─────────────────────────────────────────────
        "wt_prepare_apply_diffs" => dr::wt_prepare_apply_diffs(&vec_values(payload, "edits")),
        "wt_prepare_edit_file" => dr::wt_prepare_edit_file(
            &vec_values(payload, "edits"),
            opt_str(payload, "batch_path"),
        ),
        "wt_format_py_syntax_guard" => Value::String(dr::wt_format_py_syntax_guard(
            req_str(payload, "rel_path")?,
            opt_bool(payload, "is_new", false),
            req_str(payload, "where")?,
        )),
        "wt_format_write_file_ok" => dr::wt_format_write_file_ok(
            req_str(payload, "rel_path")?,
            req_str(payload, "abs_target")?,
            opt_bool(payload, "existed", false),
            opt_usize(payload, "old_lines", 0),
            req_str(payload, "final_content")?,
            opt_str(payload, "description").unwrap_or(""),
            opt_bool(payload, "append", false),
            opt_str(payload, "appended_content").unwrap_or(""),
        ),
        "wt_order_admission_locks" => Value::Array(dr::wt_order_admission_locks(
            payload.get("sessions").unwrap_or(&Value::Null),
        )),

        // ── read_tools.py ───────────────────────────────────────────────────
        "rt_resolve_abs_within_roots" => dr::rt_resolve_abs_within_roots(
            req_str(payload, "absolute")?,
            &vec_strings(payload, "roots"),
        )
        .unwrap_or(Value::Null),
        "rt_format_read_files_text" => Value::String(dr::rt_format_read_files_text(
            &vec_strings(payload, "parts"),
            &vec_strings(payload, "swapped_paths"),
        )),
        "rt_normalize_video_args" => dr::rt_normalize_video_args(
            payload.get("path").unwrap_or(&Value::Null),
            payload.get("user_id").unwrap_or(&Value::Null),
        ),
        "rt_normalize_grep_params" => dr::rt_normalize_grep_params(
            payload.get("context_lines").unwrap_or(&Value::Null),
            payload.get("max_results").unwrap_or(&Value::Null),
            opt_i64(payload, "default_cap", 100),
            payload.get("from_line").unwrap_or(&Value::Null),
        ),

        // ── config.py & scanner.py ──────────────────────────────────────────
        "cfg_normalise_readonly_set" => {
            json!(dr::cfg_normalise_readonly_set(&vec_values(
                payload, "paths"
            )))
        }
        "cfg_project_state_for_conv" => dr::cfg_project_state_for_conv(
            payload.get("base_state").unwrap_or(&Value::Null),
            payload.get("conv_map").filter(|v| !v.is_null()),
            opt_str(payload, "conv_primary"),
            &vec_values(payload, "held_roots"),
        ),
        "cfg_add_root_plan" => dr::cfg_add_root_plan(
            payload.get("existing_map").unwrap_or(&Value::Null),
            req_str(payload, "abs_path")?,
            opt_str(payload, "preferred_name"),
            opt_str(payload, "access").unwrap_or("rw"),
        ),
        "scan_reconcile_paths" => dr::scan_reconcile_paths(
            &vec_strings(payload, "paths"),
            &vec_strings(payload, "ro_set"),
            opt_str(payload, "current_primary"),
            payload.get("current_roots").unwrap_or(&Value::Null),
        ),

        // ── managed_repository.py, branch_landing.py, lanes.py ──────────────
        "mr_recorded_decision" => dr::mr_recorded_decision(
            req_str(payload, "root")?,
            opt_str(payload, "recorded"),
            opt_str(payload, "nested_projects"),
        ),
        "mr_validate_repo_layout" => dr::mr_validate_repo_layout(
            req_str(payload, "root")?,
            req_str(payload, "toplevel")?,
            req_str(payload, "common")?,
            opt_bool(payload, "has_staged_without_commits", false),
        ),
        "bl_classify_checkpoint_error" => Value::String(
            dr::bl_classify_checkpoint_error(opt_str(payload, "detail").unwrap_or("")).to_owned(),
        ),
        "ln_cleanup_dry_run_entry" => dr::ln_cleanup_dry_run_entry(
            req_str(payload, "branch")?,
            req_str(payload, "checkout")?,
            opt_bool(payload, "dirty", false),
            opt_str(payload, "wip").unwrap_or(""),
            opt_bool(payload, "wip_contained", false),
        ),
        "ln_cleanup_wip_ref_entry" => dr::ln_cleanup_wip_ref_entry(
            req_str(payload, "branch")?,
            opt_str(payload, "wip").unwrap_or(""),
            opt_bool(payload, "contained", false),
            opt_bool(payload, "dry_run", false),
        ),

        // ── project_dispatch/continuation.py ────────────────────────────────
        "pd_cont_proposal_phase1" => dr::pd_cont_proposal_phase1(payload),
        "pd_cont_proposal_phase2" => dr::pd_cont_proposal_phase2(payload),
        "pd_cont_validate_report_turn" => Value::Bool(dr::pd_cont_validate_report_turn(
            payload.get("report").unwrap_or(&Value::Null),
            req_str(payload, "conv_id")?,
            req_str(payload, "report_turn_id")?,
            opt_f64(payload, "attempt_created_at", 0.0),
            &vec_strings(payload, "allowed_kinds"),
            req_str(payload, "error_message")?,
        )?),
        "pd_cont_worker_has_output" => Value::Bool(dr::pd_cont_worker_has_output(
            payload.get("turn").unwrap_or(&Value::Null),
            req_str(payload, "turn_id")?,
            req_str(payload, "conversation")?,
        )),
        "pd_cont_finish_completion_summary" => dr::pd_cont_finish_completion_summary(
            payload.get("settled").unwrap_or(&Value::Null),
            &vec_values(payload, "rows"),
        ),

        // ── project_dispatch/delegation.py ──────────────────────────────────
        "pd_del_validate_source_structural" => Value::Bool(dr::pd_del_validate_source_structural(
            payload.get("request").unwrap_or(&Value::Null),
            payload.get("source").unwrap_or(&Value::Null),
            payload.get("attempt").unwrap_or(&Value::Null),
        )?),
        "pd_del_worker_input_source_format" => {
            Value::String(dr::pd_del_worker_input_source_format(
                payload.get("source").unwrap_or(&Value::Null),
                payload.get("turn").unwrap_or(&Value::Null),
                opt_bool(payload, "guidance_answered", false),
            )?)
        }
        "pd_del_review_worker_validate_completed" => {
            Value::Bool(dr::pd_del_review_worker_validate_completed(
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("attempt").unwrap_or(&Value::Null),
                payload.get("turn").unwrap_or(&Value::Null),
            )?)
        }
        "pd_del_review_worker_decide" => dr::pd_del_review_worker_decide(payload)?,

        // ── project_dispatch/publication.py ─────────────────────────────────
        "pd_pub_identity_changed" => Value::Bool(dr::pd_pub_identity_changed(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("binding").unwrap_or(&Value::Null),
        )),
        "pd_pub_check_assignment_and_pairs" => dr::pd_pub_check_assignment_and_pairs(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("receipt").unwrap_or(&Value::Null),
            payload.get("binding").unwrap_or(&Value::Null),
            payload.get("assignment").unwrap_or(&Value::Null),
        ),
        "pd_pub_associated_receipt_match" => dr::pd_pub_associated_receipt_match(
            payload.get("assignment").unwrap_or(&Value::Null),
            payload.get("row").unwrap_or(&Value::Null),
            req_str(payload, "task_id")?,
            opt_str(payload, "row_proj_resolved").unwrap_or(""),
            opt_str(payload, "req_proj_resolved").unwrap_or(""),
            opt_str(payload, "binding_proj_resolved").unwrap_or(""),
            opt_str(payload, "admission_key").unwrap_or("_projectDispatchAdmission"),
        )
        .unwrap_or(Value::Null),

        // ── project_dispatch/scope.py, service.py, shared_files.py ──────────
        "pd_scope_admit_profile_check" => dr::pd_scope_admit_profile_check(payload),
        "pd_svc_validate_publish_precheck" => Value::Bool(dr::pd_svc_validate_publish_precheck(
            payload.get("view").unwrap_or(&Value::Null),
            payload.get("result_revision").unwrap_or(&Value::Null),
            opt_str(payload, "expected_checkpoint_sha"),
        )?),
        "pd_svc_collect_cancel_attempts" => json!(dr::pd_svc_collect_cancel_attempts(
            opt_str(payload, "execution_attempt_id"),
            req_str(payload, "recipient_id")?,
            req_str(payload, "coordinator_id")?,
            &vec_values(payload, "tasks"),
        )),
        "pd_sf_validate_delivered" => Value::Bool(dr::pd_sf_validate_delivered(payload)?),

        // ── project_dispatch/repository.py, segmented.py, history.py, admission.py
        "pd_repo_check_rework_predecessor" => Value::Bool(dr::pd_repo_check_rework_predecessor(
            payload.get("prior").unwrap_or(&Value::Null),
            payload.get("predecessor").unwrap_or(&Value::Null),
            req_str(payload, "tenant")?,
        )?),
        "pd_repo_validate_coordinator_request" => {
            Value::Bool(dr::pd_repo_validate_coordinator_request(
                payload.get("request").unwrap_or(&Value::Null),
                payload.get("source").unwrap_or(&Value::Null),
                payload.get("expected_delegation").unwrap_or(&Value::Null),
                &vec_strings(payload, "admitted_models"),
                &vec_strings(payload, "issued_tools"),
                &vec_strings(payload, "issued_mcp_servers"),
            )?)
        }
        "pd_seg_build_migration_batch" => dr::pd_seg_build_migration_batch(
            payload.get("original").unwrap_or(&Value::Null),
            payload.get("state").unwrap_or(&Value::Null),
            &vec_strings(payload, "fields"),
            opt_usize(payload, "max_changes", 200),
            opt_usize(payload, "max_bytes", 1_000_000),
        )?,
        "pd_hist_legacy_page" => Value::Array(dr::pd_hist_legacy_page(
            &vec_values(payload, "assignments"),
            req_str(payload, "prefix")?,
            opt_str(payload, "after").unwrap_or(""),
            opt_bool(payload, "reverse", false),
            opt_usize(payload, "page_rows", 50),
        )),
        "pd_hist_validate_index_page" => Value::Array(dr::pd_hist_validate_index_page(
            payload.get("rows").unwrap_or(&Value::Null),
            opt_str(payload, "after").unwrap_or(""),
            opt_usize(payload, "max_page_rows", 100),
        )?),
        "pd_adm_select_account_nonce" => dr::pd_adm_select_account_nonce(
            payload.get("assigned").unwrap_or(&Value::Null),
            opt_bool(payload, "is_resume", false),
        )
        .map(Value::String)
        .unwrap_or(Value::Null),
        "pd_adm_check_reservation_counter" => dr::pd_adm_check_reservation_counter(
            payload.get("stored").unwrap_or(&Value::Null),
            req_str(payload, "work_id")?,
            req_str(payload, "account_nonce")?,
            opt_bool(payload, "continued", false),
        )?,
        "pd_adm_advance_reservation" => json!(dr::pd_adm_advance_reservation(
            payload.get("counter").unwrap_or(&Value::Null),
            req_str(payload, "work_id")?,
            req_str(payload, "account_nonce")?,
            opt_i64(payload, "reservation_ordinal", 0),
        )?),

        _ => {
            if let Some(res) = crate::rpc_part2_heavy6::dispatch_heavy6(op, payload) {
                return res.map(Some);
            }
            return Ok(None);
        }
    };
    Ok(Some(val))
}
