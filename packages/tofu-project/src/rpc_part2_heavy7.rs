//! RPC routing for Wave 4B-3C-4 (`deep_retire_part4`) ops.

use serde_json::{json, Map, Value};

use crate::deep_retire_part4 as p4;
use crate::error::ProjectResult;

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

fn vec_i64s(p: &Value, k: &str) -> Vec<i64> {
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

pub fn dispatch_heavy7(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    let out: ProjectResult<Value> = match op {
        // ── dependencies.py ─────────────────────────────────────────────────
        "pd_dep_check_evidence" => {
            let (s, r) = p4::pd_dep_check_evidence(
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("attempt").unwrap_or(&Value::Null),
                payload.get("turn").unwrap_or(&Value::Null),
                opt_bool(payload, "owner_ok", false),
                opt_bool(payload, "unsettled_tool", false),
            );
            Ok(json!([s, r]))
        }
        "pd_dep_eval_edge" => {
            let (s, r) = p4::pd_dep_eval_edge(
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("reference").unwrap_or(&Value::Null),
                opt_str(payload, "ev_status").unwrap_or(""),
                opt_str(payload, "ev_reason").unwrap_or(""),
                payload.get("turn_rev").unwrap_or(&Value::Null),
                opt_bool(payload, "files", false),
                payload.get("delivery").unwrap_or(&Value::Null),
                payload.get("workspace").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                payload.get("expected_admission").unwrap_or(&Value::Null),
                opt_str(payload, "admission_key").unwrap_or(""),
            );
            Ok(json!([s, r]))
        }

        // ── delegation.py ───────────────────────────────────────────────────
        "pd_del_extract_prior_policy" => Ok(p4::pd_del_extract_prior_policy(
            payload.get("prior").unwrap_or(&Value::Null),
        )),
        "pd_del_check_worker_control" => p4::pd_del_check_worker_control(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("source").unwrap_or(&Value::Null),
            payload.get("origin").unwrap_or(&Value::Null),
            opt_i64(payload, "owner", 0),
            payload.get("tenant_id").unwrap_or(&Value::Null),
            opt_bool(payload, "session", false),
            opt_bool(payload, "is_continuation", false),
        )
        .map(Value::Bool),
        "pd_del_build_policy" => Ok(p4::pd_del_build_policy(
            payload.get("config").unwrap_or(&Value::Null),
            opt_str(payload, "shared_id"),
            &vec_strings(payload, "tools"),
            &vec_strings(payload, "coordinator_tools"),
            opt_str(payload, "coordinator_model").unwrap_or(""),
            opt_str(payload, "model"),
            &vec_strings(payload, "mcp_servers"),
            opt_i64(payload, "max_stalled_turns", 3),
        )),
        "pd_del_validate_source_attempt" => p4::pd_del_validate_source_attempt(
            opt_str(payload, "scope_conv_id").unwrap_or(""),
            payload.get("turn_id").unwrap_or(&Value::Null),
            payload.get("attempt_id").unwrap_or(&Value::Null),
            payload.get("task_id").unwrap_or(&Value::Null),
            payload.get("turn").unwrap_or(&Value::Null),
            payload.get("attempt").unwrap_or(&Value::Null),
            opt_bool(payload, "issued", false),
        )
        .map(|()| Value::Null),
        "pd_del_filter_steered_candidates" => {
            Ok(Value::Array(p4::pd_del_filter_steered_candidates(
                &vec_values(payload, "records"),
                opt_str(payload, "steer_block_prefix").unwrap_or(""),
            )))
        }
        "pd_del_review_changed_payload" => Ok(p4::pd_del_review_changed_payload(
            payload.get("requested").unwrap_or(&Value::Null),
            payload.get("current").unwrap_or(&Value::Null),
            opt_str(payload, "checkpoint_sha"),
        )),
        "pd_del_lead_source_payload" => Ok(p4::pd_del_lead_source_payload(
            opt_str(payload, "conv_id").unwrap_or(""),
            opt_str(payload, "turn_id").unwrap_or(""),
            opt_str(payload, "attempt_id").unwrap_or(""),
            opt_str(payload, "project").unwrap_or(""),
            opt_str(payload, "human_turn_id"),
            opt_str(payload, "words").unwrap_or(""),
        )),

        // ── service.py ──────────────────────────────────────────────────────
        "pd_svc_follow_up_check" => Ok(p4::pd_svc_follow_up_check(
            payload.get("execution").unwrap_or(&Value::Null),
            opt_str(payload, "turn_id").unwrap_or(""),
            opt_str(payload, "attempt_id").unwrap_or(""),
            payload.get("expected_revision").unwrap_or(&Value::Null),
            opt_str(payload, "command_id").unwrap_or(""),
            payload.get("current_attempt").unwrap_or(&Value::Null),
            payload.get("prev_attempt").unwrap_or(&Value::Null),
            payload.get("turn").unwrap_or(&Value::Null),
        )),
        "pd_svc_check_rework" => p4::pd_svc_check_rework(
            payload.get("old").unwrap_or(&Value::Null),
            payload.get("reference").unwrap_or(&Value::Null),
        )
        .map(|()| Value::Null),
        "pd_svc_restart_refusal_message" => Ok(Value::String(p4::pd_svc_restart_refusal_message(
            opt_str(payload, "turn_id").unwrap_or(""),
            opt_str(payload, "superseded_by"),
            opt_str(payload, "review_desc"),
        ))),
        "pd_svc_continuation_body" => Ok(p4::pd_svc_continuation_body(
            opt_str(payload, "assignment_id").unwrap_or(""),
            opt_str(payload, "attempt_id").unwrap_or(""),
            payload.get("option").unwrap_or(&Value::Null),
            payload.get("projection_revision").unwrap_or(&Value::Null),
        )),
        "pd_svc_check_review_precheck" => p4::pd_svc_check_review_precheck(
            payload.get("result").unwrap_or(&Value::Null),
            payload.get("result_revision").unwrap_or(&Value::Null),
        )
        .map(|()| Value::Null),
        "pd_svc_plan_history_evidence" => {
            let prev: Vec<(String, String)> = vec_values(payload, "previous_identities")
                .into_iter()
                .filter_map(|v| {
                    let a = v.as_array()?;
                    if a.len() == 2 {
                        Some((a[0].as_str()?.to_owned(), a[1].as_str()?.to_owned()))
                    } else {
                        None
                    }
                })
                .collect();
            Ok(p4::pd_svc_plan_history_evidence(
                &vec_values(payload, "rows"),
                &prev,
                opt_bool(payload, "include_previews", true),
            ))
        }

        // ── continuation.py ─────────────────────────────────────────────────
        "pd_cont_check_observed" => {
            let phases: Vec<(Value, String)> = vec_values(payload, "phases")
                .into_iter()
                .filter_map(|v| {
                    let a = v.as_array()?;
                    if a.len() == 2 {
                        Some((a[0].clone(), a[1].as_str()?.to_owned()))
                    } else {
                        None
                    }
                })
                .collect();
            let reported = payload.get("reported").and_then(Value::as_object);
            Ok(p4::pd_cont_check_observed(
                &phases,
                reported,
                opt_str(payload, "predecessor_status"),
            ))
        }
        "pd_cont_durable_turn_candidates" => Ok(p4::pd_cont_durable_turn_candidates(
            payload.get("before").unwrap_or(&Value::Null),
            &vec_values(payload, "later"),
            opt_str(payload, "predecessor_attempt_id").unwrap_or(""),
            opt_bool(payload, "include_predecessor", false),
            &vec_values(payload, "causes"),
        )),
        "pd_cont_filter_commitments" => Ok(p4::pd_cont_filter_commitments(
            payload.get("scope").unwrap_or(&Value::Null),
            opt_str(payload, "coord_id").unwrap_or(""),
            payload.get("binding_rev").unwrap_or(&Value::Null),
            &vec_values(payload, "rows"),
            &vec_values(payload, "due"),
        )),
        "pd_cont_witness_phase" => Ok(p4::pd_cont_witness_phase(
            &vec_values(payload, "states"),
            &vec_strings(payload, "withdrawn_reasons"),
            payload.get("has_withdrawn_prereq").and_then(Value::as_bool),
        )),
        "pd_cont_validate_attempt" => p4::pd_cont_validate_attempt(
            payload.get("execution").unwrap_or(&Value::Null),
            payload.get("attempt").unwrap_or(&Value::Null),
            opt_str(payload, "recipient_id").unwrap_or(""),
        )
        .map(|()| Value::Null),
        "pd_cont_stop_report_payload" => Ok(p4::pd_cont_stop_report_payload(
            opt_i64(payload, "owner", 0),
            opt_str(payload, "project").unwrap_or(""),
            payload.get("source").unwrap_or(&Value::Null),
            payload.get("receipt").unwrap_or(&Value::Null),
        )),
        "pd_cont_report_limit_plan" => Ok(p4::pd_cont_report_limit_plan(
            payload.get("proposal").unwrap_or(&Value::Null),
        )),
        "pd_cont_select_closing_origin" => Ok(p4::pd_cont_select_closing_origin(
            payload.get("origin").unwrap_or(&Value::Null),
            &vec_values(payload, "rows"),
            opt_str(payload, "coordinator"),
        )),
        "pd_cont_worker_blocks_check" => Ok(Value::Bool(p4::pd_cont_worker_blocks_check(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("attempt").unwrap_or(&Value::Null),
            payload.get("turn").unwrap_or(&Value::Null),
            payload.get("turn_rev").unwrap_or(&Value::Null),
            opt_bool(payload, "unsettled_tool", false),
            payload.get("delivery").unwrap_or(&Value::Null),
        ))),

        // ── shared_files.py ─────────────────────────────────────────────────
        "pd_sf_check_candidate_workspace" => p4::pd_sf_check_candidate_workspace(
            payload.get("row").unwrap_or(&Value::Null),
            opt_i64(payload, "owner", 0),
            opt_str(payload, "project").unwrap_or(""),
            opt_str(payload, "task_id").unwrap_or(""),
            opt_str(payload, "stored_root").unwrap_or(""),
        )
        .map(|()| Value::Null),
        "pd_sf_build_register_entry" => p4::pd_sf_build_register_entry(
            &vec_values(payload, "entries"),
            opt_str(payload, "identity_key").unwrap_or(""),
            opt_i64(payload, "expected_revision", -1),
            opt_usize(payload, "max_entries", 0),
            opt_str(payload, "path").unwrap_or(""),
            opt_str(payload, "purpose").unwrap_or(""),
            opt_str(payload, "content_digest").unwrap_or(""),
            opt_i64(payload, "content_len", 0),
            payload.get("source").unwrap_or(&Value::Null),
            payload.get("checkpoint").unwrap_or(&Value::Null),
            opt_str(payload, "knowledge_state").unwrap_or("candidate"),
            payload.get("now").unwrap_or(&Value::Null),
            opt_str(payload, "root").unwrap_or(""),
            payload.get("root_identity").unwrap_or(&Value::Null),
            opt_str(payload, "command_id").unwrap_or(""),
            opt_str(payload, "request_digest").unwrap_or(""),
            payload.get("tenant_id").unwrap_or(&Value::Null),
        ),

        // ── repository.py ───────────────────────────────────────────────────
        "pd_repo_select_restart_resume" => Ok(p4::pd_repo_select_restart_resume(
            payload.get("turn").unwrap_or(&Value::Null),
            payload.get("verdict").unwrap_or(&Value::Null),
            opt_bool(payload, "has_review", false),
            &vec_strings(payload, "resume_operations"),
        )),
        "pd_repo_check_conversation" => p4::pd_repo_check_conversation(
            payload.get("metadata").unwrap_or(&Value::Null),
            opt_str(payload, "normalized_project_path").unwrap_or(""),
            opt_str(payload, "expected_project").unwrap_or(""),
            opt_bool(payload, "owner_matches", false),
        )
        .map(|()| Value::Null),
        "pd_repo_check_binding" => p4::pd_repo_check_binding(
            payload.get("binding").unwrap_or(&Value::Null),
            opt_str(payload, "project").unwrap_or(""),
            opt_str(payload, "coordinator_id").unwrap_or(""),
            payload.get("expected_revision"),
        )
        .map(|v| json!(v)),
        "pd_repo_check_live_request" => p4::pd_repo_check_live_request(
            payload.get("request").unwrap_or(&Value::Null),
            opt_str(payload, "project").unwrap_or(""),
            opt_bool(payload, "check_deadline", true),
            opt_f64(payload, "now", 0.0),
        )
        .map(|()| Value::Null),
        "pd_repo_check_source_turn" => Ok(p4::pd_repo_check_source_turn(
            payload.get("source").unwrap_or(&Value::Null),
            payload.get("turn").unwrap_or(&Value::Null),
            opt_bool(payload, "owner_matches", false),
            opt_str(payload, "kind").unwrap_or("human"),
        )),

        // ── admission.py ────────────────────────────────────────────────────
        "pd_adm_build_capture_config" => Ok(p4::pd_adm_build_capture_config(
            payload.get("base_config").unwrap_or(&Value::Null),
            payload.get("binding").unwrap_or(&Value::Null),
            payload.get("assignment").unwrap_or(&Value::Null),
            payload.get("profile").unwrap_or(&Value::Null),
            opt_str(payload, "task_id").unwrap_or(""),
            payload.get("execution_limits").unwrap_or(&Value::Null),
            opt_bool(payload, "asks_human", false),
            opt_str(payload, "admission_key").unwrap_or(""),
            opt_str(payload, "workspace_task_key").unwrap_or(""),
        )),
        "pd_adm_finalize_capture_config" => Ok(p4::pd_adm_finalize_capture_config(
            payload.get("config").unwrap_or(&Value::Null),
            opt_str(payload, "mode").unwrap_or(""),
            payload.get("follows_source"),
            opt_str(payload, "follow_up_key").unwrap_or(""),
        )),
        "pd_adm_parse_presentation" => Ok(json!(p4::pd_adm_parse_presentation(opt_str(
            payload,
            "presentation"
        )))),
        "pd_adm_workspace_unavailable_recovery" => Ok(Value::String(
            p4::pd_adm_workspace_unavailable_recovery(opt_str(payload, "code").unwrap_or("")),
        )),

        // ── checkout_landing.py ─────────────────────────────────────────────
        "cl_entry_of" => p4::cl_entry_of(
            opt_str(payload, "kind").unwrap_or(""),
            opt_str(payload, "data_b64").unwrap_or(""),
            opt_bool(payload, "executable", false),
            opt_str(payload, "oid").unwrap_or(""),
            opt_bool(payload, "file_mode", true),
            opt_str(payload, "old_mode"),
            opt_str(payload, "new_mode"),
            opt_bool(payload, "use_sha256", false),
        )
        .map(|opt| opt.unwrap_or(Value::Null)),
        "cl_filter_plan_changes" => Ok(p4::cl_filter_plan_changes(&vec_values(payload, "changes"))),
        "cl_finish_generated_prep" => Ok(p4::cl_finish_generated_prep(
            &obj_map(payload, "observed_files_b64"),
            &vec_strings(payload, "observed_in_families"),
            &vec_values(payload, "steps"),
            &obj_map(payload, "before_b64"),
        )),
        "cl_finish_generated_steps" => Ok(p4::cl_finish_generated_steps(
            &vec_strings(payload, "output_paths"),
            &obj_map(payload, "observed_meta"),
            &obj_map(payload, "existing_steps"),
            &obj_map(payload, "before_entries"),
            &obj_map(payload, "committed_entries"),
            &obj_map(payload, "outputs_b64"),
            &obj_map(payload, "current_b64"),
            &obj_map(payload, "committed_b64"),
            &obj_map(payload, "before_b64"),
        )),

        // ── green_spine.py ──────────────────────────────────────────────────
        "gs_candidate_binaries" => Ok(json!(p4::gs_candidate_binaries(
            opt_str(payload, "override").unwrap_or(""),
            opt_str(payload, "code_root").unwrap_or(""),
            opt_str(payload, "repo_path"),
            opt_str(payload, "which_bin"),
        ))),
        "gs_classify_probe_run" => Ok(Value::String(p4::gs_classify_probe_run(
            opt_bool(payload, "failed", false),
            opt_bool(payload, "usable", false),
            opt_bool(payload, "has_case_selector", false),
            opt_str(payload, "output").unwrap_or(""),
        ))),
        "gs_plan_verdict_action" => Ok(p4::gs_plan_verdict_action(
            payload.get("plan").unwrap_or(&Value::Null),
            payload.get("verdict").unwrap_or(&Value::Null),
            opt_str(payload, "top").unwrap_or(""),
        )),
        "gs_format_revert_result" => Ok(p4::gs_format_revert_result(
            opt_str(payload, "top").unwrap_or(""),
            opt_str(payload, "resolved_target").unwrap_or(""),
            payload.get("culprit").unwrap_or(&Value::Null),
            payload.get("prepared").unwrap_or(&Value::Null),
            &vec_strings(payload, "failing_nodeids"),
            opt_i64(payload, "probes_run", 0),
        )),

        // ── network_command.py ──────────────────────────────────────────────
        "netcmd_classify_http_probe" => Ok(p4::netcmd_classify_http_probe(
            opt_i64(payload, "status", 0),
            opt_str(payload, "query").unwrap_or(""),
            opt_str(payload, "location").unwrap_or(""),
            opt_str(payload, "content_type_lower").unwrap_or(""),
        )),
        "netcmd_proxy_topology_epoch" => Ok(json!(p4::netcmd_proxy_topology_epoch(&vec_strings(
            payload,
            "route_ids"
        )))),
        "netcmd_decide_route" => Ok(p4::netcmd_decide_route(
            opt_str(payload, "mode").unwrap_or("auto"),
            &vec_strings(payload, "route_modes"),
            opt_bool(payload, "aborted", false),
        )),
        "netcmd_apply_env_plan" => Ok(p4::netcmd_apply_env_plan(
            opt_str(payload, "scheme").unwrap_or(""),
            opt_str(payload, "route_mode").unwrap_or(""),
            opt_str(payload, "proxy_url").unwrap_or(""),
            opt_str(payload, "command_kind").unwrap_or(""),
            opt_str(payload, "existing_ssh").unwrap_or(""),
            opt_str(payload, "connector_path").unwrap_or(""),
            opt_str(payload, "python_exe").unwrap_or(""),
            opt_f64(payload, "connect_timeout_s", 2.0),
        )),

        // ── landing_verification.py ─────────────────────────────────────────
        "lv_classify_attribution" => {
            let cf = payload
                .get("confirm_failed")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect::<Vec<_>>()
                });
            Ok(p4::lv_classify_attribution(
                &vec_strings(payload, "merged_failed"),
                &vec_strings(payload, "failing_at_tip"),
                cf.as_deref(),
                payload.get("confirm_usable").and_then(Value::as_bool),
            ))
        }
        "lv_native_engine_candidates" => Ok(json!(p4::lv_native_engine_candidates(
            opt_str(payload, "env_test_bin").unwrap_or(""),
            opt_str(payload, "env_bin").unwrap_or(""),
            &vec_strings(payload, "checkouts"),
            opt_str(payload, "which_bin").unwrap_or(""),
            opt_bool(payload, "is_nt", false),
        ))),
        "lv_format_cli_output" => Ok(p4::lv_format_cli_output(
            opt_str(payload, "command").unwrap_or(""),
            opt_str(payload, "root").unwrap_or(""),
            payload.get("result").unwrap_or(&Value::Null),
            opt_bool(payload, "json_mode", false),
        )),
        "lv_finalize_run" => Ok(p4::lv_finalize_run(
            &vec_strings(payload, "tests"),
            opt_usize(payload, "sessions_len", 1),
            opt_str(payload, "output").unwrap_or(""),
            &vec_strings(payload, "evidence"),
            &vec_strings(payload, "failed"),
            &vec_strings(payload, "collected"),
            &vec_strings(payload, "executed"),
            &vec_strings(payload, "obs_errors"),
            opt_bool(payload, "usable", true),
        )),

        // ── read_tools.py ───────────────────────────────────────────────────
        "rt_format_grep_timeout" => Ok(Value::String(p4::rt_format_grep_timeout(
            opt_str(payload, "rel_target").unwrap_or("."),
            opt_i64(payload, "io_timeout", 60),
            opt_str(payload, "formatted_partial"),
            opt_str(payload, "footer").unwrap_or(""),
        ))),
        "rt_tree_index_freshness_notice" => Ok(Value::String(p4::rt_tree_index_freshness_notice(
            payload.get("evidence").unwrap_or(&Value::Null),
        ))),
        "rt_index_chunk_env_override" => p4::rt_index_chunk_env_override(
            opt_bool(payload, "has_jobs", false),
            opt_bool(payload, "has_chunk", false),
            opt_str(payload, "jobs_raw").unwrap_or(""),
            opt_str(payload, "chunk_raw").unwrap_or(""),
        )
        .map(|opt| json!(opt)),
        "rt_withheld_from_result" => Ok(p4::rt_withheld_from_result(
            opt_bool(payload, "limit_reached", false),
            opt_bool(payload, "remainder_complete", false),
            opt_i64(payload, "remainder_total", 0),
            &vec_values(payload, "remainder_files"),
            opt_bool(payload, "remainder_capped", false),
        )),
        "rt_check_attachment_error" => Ok(p4::rt_check_attachment_error(
            opt_str(payload, "tool").unwrap_or("image"),
            opt_str(payload, "path").unwrap_or(""),
            opt_bool(payload, "resolved_present", false),
            opt_str(payload, "resolved_kind").unwrap_or(""),
            opt_bool(payload, "has_path", false),
        )),

        // ── managed_repository.py ───────────────────────────────────────────
        "mr_error_payload" => Ok(p4::mr_error_payload(
            opt_str(payload, "kind").unwrap_or("failure"),
            opt_str(payload, "root").unwrap_or(""),
            opt_str(payload, "detail").unwrap_or(""),
            opt_str(payload, "step").unwrap_or(""),
        )),
        "mr_build_manifest" => Ok(p4::mr_build_manifest(
            &vec_strings(payload, "shared"),
            &vec_strings(payload, "skipped"),
            opt_str(payload, "baseline").unwrap_or(""),
            opt_i64(payload, "large_file_bytes", 0),
            opt_i64(payload, "bulk_directory_files", 0),
            opt_str(payload, "nested_projects"),
            &vec_strings(payload, "shared_folders"),
        )),
        "mr_finalize_boundaries" => Ok(p4::mr_finalize_boundaries(
            &obj_map(payload, "units"),
            &vec_strings(payload, "projects"),
            &obj_map(payload, "project_shares"),
            &vec_strings(payload, "named_shared"),
            opt_str(payload, "nested_projects"),
        )),

        // ── modifications.py ────────────────────────────────────────────────
        "mc_check_tail_growth" => Ok(p4::mc_check_tail_growth(
            &vec_values(payload, "before"),
            &vec_values(payload, "after"),
        )),
        "mc_dedup_appended_rows" => Ok(p4::mc_dedup_appended_rows(
            &vec_strings(payload, "before_names"),
            &vec_strings(payload, "after_names"),
            &vec_values(payload, "appended_rows"),
        )),
        "mc_dedup_by_change_id" => Ok(Value::Array(p4::mc_dedup_by_change_id(&vec_values(
            payload, "rows",
        )))),
        "mc_plan_undo_step" => Ok(p4::mc_plan_undo_step(
            payload.get("mod_val").unwrap_or(&Value::Null),
            opt_bool(payload, "target_exists", false),
        )),

        // ── branch_landing.py ───────────────────────────────────────────────
        "bl_conflict_plan" => Ok(p4::bl_conflict_plan(
            opt_str(payload, "partial_tree").unwrap_or(""),
            &vec_strings(payload, "stage_records"),
        )),
        "bl_conflict_advice" => Ok(Value::String(p4::bl_conflict_advice(opt_bool(
            payload,
            "all_generated",
            false,
        )))),
        "bl_classify_merge_tree" => Ok(p4::bl_classify_merge_tree(
            opt_i64(payload, "returncode", 0),
            opt_str(payload, "stdout").unwrap_or(""),
            opt_str(payload, "stderr").unwrap_or(""),
        )),
        "bl_verdict_dict" => Ok(p4::bl_verdict_dict(
            opt_str(payload, "status").unwrap_or(""),
            opt_str(payload, "reason").unwrap_or(""),
            &vec_strings(payload, "regressions"),
            &vec_strings(payload, "preexisting"),
            &vec_strings(payload, "flaky"),
            &vec_strings(payload, "selected"),
            opt_f64(payload, "seconds", 0.0),
            opt_str(payload, "evidence").unwrap_or(""),
        )),

        // ── workspace_lease.py ──────────────────────────────────────────────
        "wl_blocking_owners" => Ok(Value::Array(p4::wl_blocking_owners(
            payload.get("writer_thread").and_then(Value::as_i64),
            opt_str(payload, "active").unwrap_or(""),
            &vec_i64s(payload, "readers"),
            &vec_i64s(payload, "file_writers"),
        ))),
        "wl_build_admission_wait" => Ok(p4::wl_build_admission_wait(
            opt_f64(payload, "started", 0.0),
            opt_f64(payload, "ended", 0.0),
            opt_str(payload, "mode").unwrap_or(""),
            opt_str(payload, "domain").unwrap_or(""),
            opt_str(payload, "root_label").unwrap_or(""),
            opt_str(payload, "outcome").unwrap_or(""),
            payload.get("waiter").unwrap_or(&Value::Null),
            opt_str(payload, "call_id").unwrap_or(""),
            payload.get("round_num").and_then(Value::as_i64),
            payload.get("holder").unwrap_or(&Value::Null),
            opt_f64(payload, "dominant_last", 0.0),
            opt_str(payload, "waiter_claims").unwrap_or(""),
            opt_str(payload, "holder_claims").unwrap_or(""),
        )),

        // ── run_command.py ──────────────────────────────────────────────────
        "rc_credential_markers" => Ok(p4::rc_credential_markers(&obj_map(
            payload,
            "credential_env",
        ))),
        "rc_filter_snapshot_targets" => Ok(p4::rc_filter_snapshot_targets(
            &vec_strings(payload, "targets"),
            opt_str(payload, "sep").unwrap_or("/"),
            &vec_strings(payload, "ignore_dirs"),
            &vec_strings(payload, "extra_ignore"),
            opt_usize(payload, "max_depth", 6),
        )),

        // ── lanes.py / delivery.py / task_delta_delivery.py final polish ────
        "ln_remove_precheck" => p4::ln_remove_precheck(
            opt_str(payload, "branch").unwrap_or(""),
            opt_str(payload, "trunk").unwrap_or(""),
            opt_str(payload, "tip").unwrap_or(""),
            opt_str(payload, "checkout"),
            opt_bool(payload, "is_lane", false),
            opt_i64(payload, "ahead", 0),
            opt_str(payload, "saved").unwrap_or(""),
        )
        .map(|()| Value::Bool(true)),
        "ln_restore_status_message" => Ok(p4::ln_restore_status_message(
            opt_str(payload, "wip").unwrap_or(""),
            opt_bool(payload, "recovered", false),
            opt_bool(payload, "wip_parent_matches_tip", false),
            opt_str(payload, "replayed"),
        )),
        "ln_cleanup_guard_entry" => Ok(p4::ln_cleanup_guard_entry(
            opt_str(payload, "branch").unwrap_or(""),
            opt_str(payload, "checkout").unwrap_or(""),
            opt_str(payload, "checkout_real").unwrap_or(""),
            opt_str(payload, "cwd_real").unwrap_or(""),
            opt_bool(payload, "in_skip", false),
            opt_bool(payload, "in_active", false),
        )),
        "ln_cleanup_finalize_entry" => Ok(p4::ln_cleanup_finalize_entry(
            opt_str(payload, "branch").unwrap_or(""),
            opt_str(payload, "checkout").unwrap_or(""),
            opt_str(payload, "outcome").unwrap_or(""),
            opt_bool(payload, "wip_unmerged", false),
            opt_str(payload, "saved_wip").unwrap_or(""),
            opt_str(payload, "wip").unwrap_or(""),
            opt_i64(payload, "delete_rc", 0),
            opt_str(payload, "delete_stderr").unwrap_or(""),
        )),
        "dlv_settle_phase1" => Ok(p4::dlv_settle_phase1(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("receipt").unwrap_or(&Value::Null),
            opt_bool(payload, "frozen", false),
            opt_bool(payload, "identity_matches", true),
        )),
        "dlv_settle_capture_needed" => Ok(Value::String(p4::dlv_settle_capture_needed(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("receipt").unwrap_or(&Value::Null),
            opt_bool(payload, "automatic", false),
            opt_bool(payload, "recapture_transient", false),
            opt_bool(payload, "failed_capture", false),
            opt_bool(payload, "retry_legacy_capture", false),
        ))),
        "dlv_deliver_pre_canonical" => Ok(p4::dlv_deliver_pre_canonical(
            payload.get("receipt").unwrap_or(&Value::Null),
            opt_bool(payload, "identity_matches", true),
            opt_str(payload, "branch").unwrap_or(""),
            opt_str(payload, "conversation_id").unwrap_or(""),
        )),
        "dlv_deliver_post_persist" => Ok(p4::dlv_deliver_post_persist(
            opt_bool(payload, "canonical_in_use", false),
            opt_str(payload, "conflict").unwrap_or(""),
            opt_bool(payload, "passed", false),
            opt_str(payload, "detail").unwrap_or(""),
            opt_str(payload, "head").unwrap_or(""),
        )),
        "dlv_retry_admitted" => Ok(Value::Bool(p4::dlv_retry_admitted(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("receipt").unwrap_or(&Value::Null),
        ))),
        "tdd_retire_identity_ok" => Ok(Value::Bool(p4::tdd_retire_identity_ok(
            payload.get("latest").unwrap_or(&Value::Null),
            opt_str(payload, "workspace_path").unwrap_or(""),
            opt_str(payload, "checkpoint").unwrap_or(""),
            opt_str(payload, "baseline").unwrap_or(""),
        ))),
        "tdd_commit_entangled_result" => Ok(p4::tdd_commit_entangled_result(
            opt_str(payload, "branch").unwrap_or(""),
            opt_str(payload, "head").unwrap_or(""),
            opt_str(payload, "conflict").unwrap_or(""),
            payload.get("evidence").unwrap_or(&Value::Null),
        )),

        // ── segmented.py & tools.py final polish ────────────────────────────
        "pd_seg_validate_index_page" => p4::pd_seg_validate_index_page(
            payload.get("page").unwrap_or(&Value::Null),
            opt_str(payload, "after").unwrap_or(""),
            opt_usize(payload, "max_rows", 100),
        ),
        "pd_seg_validate_loaded_row" => p4::pd_seg_validate_loaded_row(
            opt_str(payload, "field").unwrap_or(""),
            opt_str(payload, "ident").unwrap_or(""),
            payload.get("row").unwrap_or(&Value::Null),
        ),
        "pd_seg_check_indexed_row" => p4::pd_seg_check_indexed_row(
            payload.get("found").unwrap_or(&Value::Null),
            payload.get("item").unwrap_or(&Value::Null),
            opt_str(payload, "budget"),
            opt_str(payload, "source"),
        )
        .map(|()| Value::Bool(true)),
        "pd_seg_check_cohort_count" => p4::pd_seg_check_cohort_count(
            opt_i64(payload, "count", 0),
            payload.get("row").unwrap_or(&Value::Null),
            opt_str(payload, "kind").unwrap_or("budget"),
            opt_str(payload, "source"),
        )
        .map(|()| Value::Bool(true)),
        "pd_seg_collect_dep_fetches" => Ok(p4::pd_seg_collect_dep_fetches(
            payload.get("row").unwrap_or(&Value::Null),
            opt_bool(payload, "include_policy", true),
        )),
        "pd_seg_validate_discover_row" => p4::pd_seg_validate_discover_row(
            payload.get("item").unwrap_or(&Value::Null),
            payload.get("row").unwrap_or(&Value::Null),
        ),
        "pd_seg_validate_settled_stop" => p4::pd_seg_validate_settled_stop(
            payload.get("item").unwrap_or(&Value::Null),
            payload.get("row").unwrap_or(&Value::Null),
        )
        .map(Value::Bool),
        "pd_seg_ensure_ready_plan" => p4::pd_seg_ensure_ready_plan(
            payload.get("current").unwrap_or(&Value::Null),
            payload.get("marker").unwrap_or(&Value::Null),
            opt_bool(payload, "has_original", false),
            opt_str(payload, "format_tag").unwrap_or(""),
            &vec_strings(payload, "fields"),
        ),
        "tl_classify_read_specs" => Ok(Value::Array(p4::tl_classify_read_specs(&vec_values(
            payload, "reads",
        )))),
        "ops_compute_diff_batch" => Ok(p4::ops_compute_diff_batch(
            opt_str(payload, "content").unwrap_or(""),
            &vec_values(payload, "ops"),
        )),
        "tidx_plan_note_write" => Ok(Value::Array(p4::tidx_plan_note_write(
            opt_str(payload, "abs_path").unwrap_or(""),
            &vec_strings(payload, "roots"),
            &vec_strings(payload, "ignore_rule_files"),
        ))),
        "ta_parse_admission_timeout" => {
            p4::ta_parse_admission_timeout(opt_str(payload, "raw").unwrap_or("")).map(|opt| {
                match opt {
                    Some(v) => json!(v),
                    None => Value::Null,
                }
            })
        }
        "sd_resolve_owning_interpreter" => Ok(Value::String(p4::sd_resolve_owning_interpreter(
            opt_str(payload, "python").unwrap_or(""),
            opt_str(payload, "prefix").unwrap_or(""),
            opt_str(payload, "pth_name").unwrap_or(""),
            opt_bool(payload, "is_nt", false),
        ))),
        "uf_valid_postimage" => Ok(Value::Bool(p4::uf_valid_postimage(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "rr_normalize_paths" => p4::rr_normalize_paths(
            payload.get("paths").unwrap_or(&Value::Null),
            opt_usize(payload, "max_chars", 4096),
        )
        .map(|v| json!(v)),
        "oi_parse_status_result" => p4::oi_parse_status_result(
            opt_i64(payload, "returncode", 0),
            opt_str(payload, "stdout").unwrap_or(""),
            opt_str(payload, "stderr").unwrap_or(""),
        ),

        _ => return None,
    };
    Some(out)
}
