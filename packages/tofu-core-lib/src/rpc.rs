//! JSON-lines RPC dispatcher for `tofu-core-lib-cli`.

#![forbid(unsafe_code)]

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::cost_engine::{
    accumulate_usage_into, billable_usage_evidence, cache_write_1h_tokens,
    canonicalize_usage_cache_keys, component_amount, compute_cost, evidence_observe, evidence_take,
    fold_stored_quotes, has_complete_price, has_receipt_evidence, is_responses_usage,
    merge_usage_observations, merge_usage_totals, normalize_usage_custom, observed_cache_read,
    observed_usage_totals, py_round, receipt_identity, reported_responses_input_usage,
    responses_input_usage_evidence, split_input_tokens, synthesize_usage, usage_cache_convention,
    usage_population, validate_reported_usage_counters,
};
use crate::error::{CoreError, CoreResult};
use crate::git_benchmark::{
    bench_acceptance_decision, bench_acceptance_decision_v2, bench_budget_status,
    bench_canonical_usage, bench_paired_quality_interval, bench_public_price_cost,
    bench_validate_record, bench_validate_release_task_matrix_v2, gcp_checkpoint_harness_path,
    gcp_checkpoint_metadata_path, gcp_forbidden_checkpoint_paths, gcp_normalize_checkpoint_path,
    gcp_parse_publication_refs, gcp_semantic_gate_paths, ic_clean_origin, ic_conflict_files_from,
    ic_parse_ls_tree_estimate, ic_parse_name_status_z, ic_parse_numstat, ic_parse_porcelain_z,
    ic_parse_worktree_inventory, ic_resolve_writer_task_id, ic_restore_vite_graph_plan,
    ic_safe_task, kimi_k3_price_card, lgc_aggregate_settlement_status, lgc_parse_changed_paths_z,
    lgc_parse_tree_changes_z, lgc_plan_index_publication, lgc_valid_source_ref,
};
use crate::network_auth::{
    canonical_principal_json, claimed_peer, cookies_from_fields, cookies_from_storage_state,
    describe_proxy_route, encode_principal, export_fabric_observations, host_matches_bypass,
    host_matches_domain, inject_proxy_credential, is_loopback_peer, is_subscription_host,
    merge_relay_settings, missing_required_fields, netpath_bounded_probe_interval,
    netpath_is_exempt_host, netpath_is_ip_literal, netpath_load_states, netpath_record_outcome,
    netpath_reevaluate, netpath_restored_timestamp, netpath_status_summary,
    network_routes_status_summary, normalize_domain, normalize_private_host, origin_key,
    parse_cookie_header, pool_note_outcome_update, rank_route_ids, redact_auth_source_row,
    sanitize_bypass_domains, sanitize_private_hosts_store, sanitize_proxy_pool, scrub_secret,
    sign_peer, sign_principal, validate_auth_source_fields, verify_principal_claim,
    with_spec_auth_source_row,
};
use crate::ops_state::{
    bg_deliv_completion_config, bg_deliv_extract_deliveries, la_accept_delegated_restart_mut,
    la_begin_delegated_action_mut, la_check_delegation_doc, la_check_restart_admission,
    la_claim_restart_notice_mut, la_consume_any_mut, la_consume_mut, la_consume_restart_mut,
    la_cooldown_remaining, la_covered_scopes, la_create_request_mut, la_decide_mut,
    la_delegated_action_id, la_delegation_coverage, la_delegation_view, la_detect_lifecycle_calls,
    la_filter_and_sort_actions, la_finish_restart_notice_mut, la_latest_restart_failure,
    la_list_records, la_note_restart_notice_mut, la_observed_restart, la_parse_and_merge_history,
    la_parse_blackouts, la_provenance_assurance, la_record_delegated_refusal_mut,
    la_record_operator_pass_mut, la_record_restart_outcome, la_record_restart_preparation,
    la_require_human_provenance, la_restart_blackouts, la_restart_notices_filter,
    la_rollback_restart_stamp_mut, la_set_delegation_mut, la_settle_delegated_action_mut,
    la_stamp_restart_mut, la_sweep_expired_doc, la_validate_document, la_validate_router_identity,
    la_validate_token, mq_build_user_msg, mq_dispatchable_rows, obs_admit_phase_details,
    obs_admit_phase_identity, obs_bounded, obs_normalize_route_template,
    obs_render_prometheus_lines, raw_archive_pack, wf_parse_snapshot, wf_turn_fingerprints,
};
use crate::pycompat::{py_str, strict_int};
use crate::telemetry_traj::{
    account_quota_cache_key, add_observed_deltas, aggregate_endpoint_metrics,
    aggregate_model_health, aggregate_quota_by_model, atif_needs_reconstruct,
    build_prompt_profile_evidence, codex_rate_limit_event_headers, coerce_text,
    context_experiment_arm, estimate_tokens_cjk, flatten_trajectory, group_key_stats_by_provider,
    normalize_context_experiment_flags, normalize_quota_cache_key, parse_codex_quota_headers,
    parse_codex_usage_payload, prompt_profile_evidence_matches, usage_bounded_label,
    usage_query_for_key, usage_query_summary, usage_record_day_bucket, usage_retained_day,
    usage_sanitize_days, validated_schema_fingerprint, validated_tool_schema_token_count,
};
use crate::turn_contracts::{
    append_client_trace_observation, background_command_completion,
    background_command_injection_record, bound_projection_completion_previews,
    bounded_completion_preview, bounded_trace_rows, check_require_human_turn,
    command_result_status, compact_trace_document_with_budget, completion_outcome,
    extract_proposed_plan, is_nonhuman_notice, legacy_turn_image_payload_desc,
    merge_client_trace_evidence, normalize_handoff_round, plan_execution_document,
    plan_execution_model_prompt, proposed_plan_document, proposed_plan_id, resolve_initiator,
    resolve_turn_initiator, sanitize_trace_value, steer_author_turn, steered_input_turn,
    with_max_status_entries, BG_COMMAND_MAX_LEN, BG_RESULT_PREVIEW_MAX_LEN,
    TRACE_MAX_PERSISTED_BYTES,
};
use crate::turn_projection::{
    apply_projection_patch, build_projection_patch, build_turn_ctx_snapshot,
    change_without_provider_replay, is_text_projection_patch, normalize_projection_document,
    projection_helper_dispatch, projection_patch_without_provider_replay,
    projection_translation_state, projection_with_reference_tool_segments,
    projection_with_restored_browser_evidence, projection_without_provider_replay,
    segments_helper_dispatch, stable_segments_finalize, stable_segments_prepare,
    turn_without_provider_replay, turns_with_lazy_legacy_images,
    turns_with_referenced_projection_fields, turns_with_shared_tool_documents,
    with_turn_context_snapshot,
};
use crate::turn_timeline::{
    capture_compaction_boundary, compaction_attribution_from_receipt, eviction_index,
    fold_activity_timeline, helper_dispatch as timeline_helper_dispatch,
    normalize_activity_timeline, normalize_entry, with_max_entries,
};
use crate::vault_api_utils::{
    api_resp_v4_problem_spec, api_v4_legacy_requires_upgrade, api_v4_rewrite_path,
    api_v4_success_envelope, branch_classify_title, css_bundle_content, css_minify,
    eh_analyze_dist_info, eh_analyze_shadow_so, eh_canonical_name, eh_correlate_issues,
    eh_strip_ext_suffix, error_fingerprint, ev_check_readable, ev_execution_event_time_ms,
    ev_is_ignorable, ev_stamp, ev_validate_stream, ev_version, ev_without,
    hg_answered_guidance_round, hg_preserve_guidance_answers, hg_require_declared_choice,
    hg_require_request_id, image_sniff_mime, jsonc_compute_merge, jsonc_merge_exclude_dict,
    jsonc_merge_exclude_list, jsonc_strip, media_attachment_ref, media_attachment_source_url,
    media_document_text_budget, media_format_projection_block, media_mcp_image_plan,
    media_select_bounded_chunks, mr_normalize_entry, mr_normalize_pricing, mr_routing_cost_per_1k,
    paper_hash, paper_safe_hash_dir, pptx_distribute_runs, qr_detect_terminal_matrices,
    qr_is_valid_matrix, qr_matrix_to_png_data_uri, qr_signature, qr_value_to_matrix,
    rich_resp_validate_blocks, rp_decode_proxy_json_value, rp_extract_bool, rp_extract_int,
    rp_extract_str, rp_reject_unknown_keys, safe_fetch_ip_is_public, secret_env_binding,
    secret_env_bound_binding, secret_env_hint, secret_env_verify, shutdown_append_boot,
    shutdown_classify_marker, shutdown_is_restart_storm, shutdown_mark_clean_doc,
    shutdown_mark_drained_doc, sp_find_markers, sp_strip_tab, ui_nav_build_directory,
    utils_bracket_match_fix, utils_repair_json, utils_safe_float, vault_build_index,
    vault_entry_revision, vault_env_var_name, vault_hint, vault_is_channel_entry, vault_meta,
    vault_normalize_name, vault_parse_pypirc_password, vault_plan_run_command_env,
    vault_requested_run_command_names,
};
use crate::{PROTOCOL_VERSION, VERSION};

/// Per-daemon state for stateful engines.
#[derive(Default)]
pub struct RpcState {
    pub requests_handled: u64,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Return all registered RPC operation names.
pub fn list_ops() -> Vec<&'static str> {
    vec![
        "version",
        "ping",
        "ops",
        // plan_contract
        "plan.extract_proposed_plan",
        "plan.proposed_plan_id",
        "plan.proposed_plan_document",
        "plan.plan_execution_document",
        "plan.plan_execution_model_prompt",
        // background_command_projection
        "bg.bounded_completion_preview",
        "bg.bound_projection_completion_previews",
        "bg.injection_record",
        "bg.command_result_status",
        "bg.completion_outcome",
        "bg.background_command_completion",
        "bg.normalize_handoff_round",
        // turn_initiation
        "initiation.is_nonhuman_notice",
        "initiation.resolve_initiator",
        "initiation.resolve_turn_initiator",
        "initiation.steer_author_turn",
        "initiation.steered_input_turn",
        "initiation.check_require_human_turn",
        // turn_image_transport
        "turn_image.legacy_payload_desc",
        // turn_trace_contract
        "trace.compact_document",
        "trace.append_client_observation",
        "trace.merge_client_evidence",
        "trace.sanitize_value",
        "trace.bounded_rows",
        // turn_activity_timeline
        "timeline.normalize",
        "timeline.normalize_entry",
        "timeline.eviction_index",
        "timeline.fold",
        "timeline.capture_compaction_boundary",
        "timeline.compaction_attribution",
        // turn_projection_patch
        "projection.build_turn_ctx_snapshot",
        "projection.with_turn_context_snapshot",
        "projection.translation_state",
        "projection.normalize_document",
        "projection.is_text_patch",
        "projection.build_patch",
        "projection.apply_patch",
        // turn_projection_segments
        "segments.stable_prepare",
        "segments.stable_finalize",
        "segments.without_provider_replay",
        "segments.turn_without_provider_replay",
        "segments.patch_without_provider_replay",
        "segments.change_without_provider_replay",
        "segments.with_reference_tool_segments",
        "segments.with_restored_browser_evidence",
        "segments.turns_with_referenced_projection_fields",
        "segments.turns_with_shared_tool_documents",
        "segments.turns_with_lazy_legacy_images",
        "timeline.helper",
        "projection.helper",
        "segments.helper",
        // cost & request_quotes
        "cost.accumulate_usage",
        "cost.normalize_usage",
        "cost.responses_input_usage_evidence",
        "cost.reported_responses_input_usage",
        "cost.is_responses_usage",
        "cost.observed_cache_read",
        "cost.canonicalize_usage_cache_keys",
        "cost.usage_cache_convention",
        "cost.split_input_tokens",
        "cost.observed_usage_totals",
        "cost.validate_reported_usage_counters",
        "cost.billable_usage_evidence",
        "cost.synthesize_usage",
        "cost.merge_usage_totals",
        "cost.cache_write_1h_tokens",
        "cost.compute_cost",
        "cost.py_round",
        "quotes.receipt_identity",
        "quotes.usage_population",
        "quotes.merge_usage_observations",
        "quotes.has_complete_price",
        "quotes.component_amount",
        "quotes.has_receipt_evidence",
        "quotes.evidence_observe",
        "quotes.evidence_take",
        "quotes.fold_stored_quotes",
        // trajectory, flags, dispatch_stats, subscription_quota, usage_tracker, context_telemetry
        "traj.coerce_text",
        "traj.atif_needs_reconstruct",
        "traj.flatten",
        "exp_flags.normalize",
        "exp_flags.arm",
        "dispatch_stats.aggregate_quota_by_model",
        "dispatch_stats.aggregate_endpoint_metrics",
        "dispatch_stats.aggregate_model_health",
        "dispatch_stats.group_key_stats_by_provider",
        "quota.normalize_cache_key",
        "quota.parse_codex_usage_payload",
        "quota.codex_rate_limit_event_headers",
        "quota.parse_codex_quota_headers",
        "quota.add_observed_deltas",
        "quota.account_cache_key",
        "usage.bounded_label",
        "usage.retained_day",
        "usage.sanitize_days",
        "usage.record_day_bucket",
        "usage.query_for_key",
        "usage.query_summary",
        "ctx_tel.validated_schema_fingerprint",
        "ctx_tel.validated_tool_schema_token_count",
        "ctx_tel.estimate_tokens_cjk",
        "ctx_tel.build_prompt_profile_evidence",
        "ctx_tel.prompt_profile_evidence_matches",
        // Cluster C: trusted_proxy, private_hosts, auth_sources, netpath, proxy, network_routes, relay_config
        "trusted_proxy.is_loopback_peer",
        "trusted_proxy.sign",
        "trusted_proxy.claimed_peer",
        "trusted_proxy.canonical_principal_json",
        "trusted_proxy.encode_principal",
        "trusted_proxy.sign_principal",
        "trusted_proxy.verify_principal_claim",
        "priv_hosts.normalize",
        "priv_hosts.sanitize_store",
        "auth_src.normalize_domain",
        "auth_src.host_matches",
        "auth_src.cookies_from_fields",
        "auth_src.parse_cookie_header",
        "auth_src.cookies_from_storage_state",
        "auth_src.missing_required_fields",
        "auth_src.validate_fields",
        "auth_src.redact_row",
        "auth_src.with_spec",
        "netpath.bounded_probe_interval",
        "netpath.is_ip_literal",
        "netpath.is_exempt_host",
        "netpath.reevaluate",
        "netpath.record_outcome",
        "netpath.restored_timestamp",
        "netpath.load_states",
        "netpath.status_summary",
        "proxy.is_subscription_host",
        "proxy.sanitize_pool",
        "proxy.inject_credential",
        "proxy.pool_note_outcome",
        "proxy.host_matches_bypass",
        "proxy.sanitize_bypass_domains",
        "proxy.scrub_secret",
        "proxy.describe_route",
        "net_routes.origin_key",
        "net_routes.rank_route_ids",
        "net_routes.status_summary",
        "net_routes.export_fabric_observations",
        "relay.merge_settings",
        // Cluster E: lifecycle_approval, observability, write_freshness, background_command_delivery, message_queue, raw_archive
        "la.validate_document",
        "la.sweep_expired",
        "la.record_restart_preparation",
        "la.record_restart_outcome",
        "la.latest_restart_failure",
        "la.create_request_mut",
        "la.require_human_provenance",
        "la.provenance_assurance",
        "la.decide_mut",
        "la.list_records",
        "la.validate_token",
        "la.consume_mut",
        "la.consume_any_mut",
        "la.cooldown_remaining",
        "la.stamp_restart_mut",
        "la.rollback_restart_stamp_mut",
        "la.consume_restart_mut",
        "la.record_operator_pass_mut",
        "la.delegation_coverage",
        "la.covered_scopes",
        "la.validate_router_identity",
        "la.delegation_view",
        "la.set_delegation_mut",
        "la.check_delegation_doc",
        "la.delegated_action_id",
        "la.observed_restart",
        "la.parse_blackouts",
        "la.restart_blackouts",
        "la.check_restart_admission",
        "la.begin_delegated_action_mut",
        "la.record_delegated_refusal_mut",
        "la.settle_delegated_action_mut",
        "la.accept_delegated_restart_mut",
        "la.restart_notices_filter",
        "la.note_restart_notice_mut",
        "la.claim_restart_notice_mut",
        "la.finish_restart_notice_mut",
        "la.parse_and_merge_history",
        "la.filter_and_sort_actions",
        "la.detect_lifecycle_calls",
        "obs.bounded",
        "obs.normalize_route_template",
        "obs.admit_phase_identity",
        "obs.admit_phase_details",
        "obs.render_prometheus_lines",
        "wf.turn_fingerprints",
        "wf.parse_snapshot",
        "bg_deliv.completion_config",
        "bg_deliv.extract_deliveries",
        "mq.dispatchable_rows",
        "mq.build_user_msg",
        "raw_archive.pack",
        // Cluster D: benchmark_contract, git_checkpoint_policy, integration_control, linear_git_checkpoint
        "bench.kimi_k3_price_card",
        "bench.validate_release_task_matrix_v2",
        "bench.validate_record",
        "bench.canonical_usage",
        "bench.public_price_cost",
        "bench.paired_quality_interval",
        "bench.acceptance_decision",
        "bench.acceptance_decision_v2",
        "bench.budget_status",
        "gcp.normalize_checkpoint_path",
        "gcp.forbidden_checkpoint_paths",
        "gcp.semantic_gate_paths",
        "gcp.checkpoint_harness_path",
        "gcp.checkpoint_metadata_path",
        "gcp.parse_publication_refs",
        "ic.safe_task",
        "ic.clean_origin",
        "ic.parse_ls_tree_estimate",
        "ic.conflict_files_from",
        "ic.parse_name_status_z",
        "ic.parse_numstat",
        "ic.parse_porcelain_z",
        "ic.parse_worktree_inventory",
        "ic.resolve_writer_task_id",
        "ic.restore_vite_graph_plan",
        "lgc.valid_source_ref",
        "lgc.parse_changed_paths_z",
        "lgc.parse_tree_changes_z",
        "lgc.plan_index_publication",
        "lgc.aggregate_settlement_status",
        // Cluster F: qr, vault, secret_envelope, jsonc, model_registration, request_parser, media, api, utils, css, event_envelope, error_fingerprint, branch_meta, ui_nav, human_gate, shutdown_marker, env_health, rich_resp, settings_panels, safe_fetch, paper, image, pptx
        "qr.is_valid_matrix",
        "qr.detect_terminal_matrices",
        "qr.matrix_to_png_data_uri",
        "qr.signature",
        "vault.normalize_name",
        "vault.hint",
        "vault.env_var_name",
        "vault.is_channel_entry",
        "vault.meta",
        "vault.entry_revision",
        "vault.requested_run_command_names",
        "vault.plan_run_command_env",
        "vault.build_index",
        "vault.parse_pypirc_password",
        "secret_env.hint",
        "secret_env.binding",
        "secret_env.bound_binding",
        "secret_env.verify",
        "jsonc.strip",
        "jsonc.merge_exclude_dict",
        "jsonc.merge_exclude_list",
        "jsonc.compute_merge",
        "model_reg.normalize_pricing",
        "model_reg.normalize_entry",
        "model_reg.routing_cost_per_1k",
        "req_parse.decode_proxy_json_value",
        "req_parse.reject_unknown_keys",
        "req_parse.extract_str",
        "req_parse.extract_int",
        "req_parse.extract_bool",
        "media.document_text_budget",
        "media.attachment_source_url",
        "media.attachment_ref",
        "media.select_bounded_chunks",
        "media.format_projection_block",
        "media.mcp_image_plan",
        "api_resp.v4_problem_spec",
        "api_v4.rewrite_path",
        "api_v4.legacy_requires_upgrade",
        "api_v4.success_envelope",
        "utils.bracket_match_fix",
        "utils.repair_json",
        "utils.safe_float",
        "css.minify",
        "css.bundle_content",
        "ev_env.execution_event_time_ms",
        "ev_env.stamp",
        "ev_env.without",
        "ev_env.version",
        "ev_env.is_ignorable",
        "ev_env.check_readable",
        "ev_env.validate_stream",
        "err_fp.fingerprint",
        "branch_meta.classify",
        "ui_nav.build_directory",
        "human_gate.require_request_id",
        "human_gate.require_declared_choice",
        "human_gate.answered_guidance_round",
        "human_gate.preserve_guidance_answers",
        "shutdown.classify_marker",
        "shutdown.mark_clean_doc",
        "shutdown.mark_drained_doc",
        "shutdown.append_boot",
        "shutdown.is_restart_storm",
        "env_health.canonical_name",
        "env_health.strip_ext_suffix",
        "env_health.analyze_dist_info",
        "env_health.analyze_shadow_so",
        "env_health.correlate_issues",
        "rich_resp.validate_blocks",
        "settings_panels.find_markers",
        "settings_panels.strip_tab",
        "safe_fetch.ip_is_public",
        "paper.hash",
        "paper.safe_hash_dir",
        "img.sniff_mime",
        "pptx.distribute_runs",
    ]
}

fn opt_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(strict_int)
        .filter(|&n| n >= 0)
        .map(|n| n as usize)
        .unwrap_or(default)
}

/// Dispatch a single RPC operation.
pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> CoreResult<Value> {
    let max_entries = payload
        .get("max_entries")
        .and_then(strict_int)
        .filter(|&n| n >= 0)
        .map(|n| n as usize);
    let max_status = payload
        .get("max_status_entries")
        .and_then(strict_int)
        .filter(|&n| n >= 0)
        .map(|n| n as usize);
    with_max_entries(max_entries, || {
        with_max_status_entries(max_status, || dispatch_op_inner(state, op, payload))
    })
}

fn dispatch_op_inner(state: &mut RpcState, op: &str, payload: &Value) -> CoreResult<Value> {
    state.requests_handled = state.requests_handled.saturating_add(1);
    match op {
        "version" => Ok(json!({
            "crate": "tofu-core-lib",
            "version": VERSION,
            "protocol": PROTOCOL_VERSION,
            "pid": std::process::id(),
        })),
        "ping" => Ok(json!({
            "pong": true,
            "pid": std::process::id(),
            "requests_handled": state.requests_handled,
        })),
        "ops" => Ok(json!(list_ops())),

        // ---- plan_contract ----
        "plan.extract_proposed_plan" => {
            let text = payload.get("text").unwrap_or(&Value::Null);
            Ok(match extract_proposed_plan(text) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "plan.proposed_plan_id" => {
            let text = payload
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| CoreError::type_err("text must be a string"))?;
            Ok(Value::String(proposed_plan_id(text)))
        }
        "plan.proposed_plan_document" => {
            let value = payload.get("value");
            let content_supplied = payload
                .get("content_supplied")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let content = payload.get("content");
            Ok(proposed_plan_document(value, content_supplied, content).unwrap_or(Value::Null))
        }
        "plan.plan_execution_document" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(plan_execution_document(value).unwrap_or(Value::Null))
        }
        "plan.plan_execution_model_prompt" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(plan_execution_model_prompt(value)?))
        }

        // ---- background_command_projection ----
        "bg.bounded_completion_preview" => {
            let meta = payload
                .get("metadata")
                .and_then(Value::as_object)
                .ok_or_else(|| CoreError::type_err("metadata must be an object"))?;
            let cmd_lim = opt_usize(payload, "command_limit", BG_COMMAND_MAX_LEN);
            let prev_lim = opt_usize(payload, "preview_limit", BG_RESULT_PREVIEW_MAX_LEN);
            Ok(Value::Object(bounded_completion_preview(
                meta, cmd_lim, prev_lim,
            )))
        }
        "bg.bound_projection_completion_previews" => {
            let mut proj = payload
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| CoreError::type_err("projection must be an object"))?;
            let cmd_lim = opt_usize(payload, "command_limit", BG_COMMAND_MAX_LEN);
            let prev_lim = opt_usize(payload, "preview_limit", BG_RESULT_PREVIEW_MAX_LEN);
            bound_projection_completion_previews(&mut proj, cmd_lim, prev_lim);
            Ok(Value::Object(proj))
        }
        "bg.injection_record" => {
            let ev = payload
                .get("event")
                .and_then(Value::as_object)
                .ok_or_else(|| CoreError::value("Invalid background-command receipt batch"))?;
            let attempt_id = payload
                .get("attempt_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            background_command_injection_record(ev, attempt_id)
        }
        "bg.command_result_status" => {
            let res = payload.get("result").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Object(command_result_status(res)))
        }
        "bg.completion_outcome" => {
            let meta = payload
                .get("metadata")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Object(completion_outcome(&meta)))
        }
        "bg.background_command_completion" => {
            let pl = payload
                .get("payload")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let cmd_lim = opt_usize(payload, "command_limit", BG_COMMAND_MAX_LEN);
            let prev_lim = opt_usize(payload, "preview_limit", BG_RESULT_PREVIEW_MAX_LEN);
            Ok(background_command_completion(&pl, cmd_lim, prev_lim).unwrap_or(Value::Null))
        }
        "bg.normalize_handoff_round" => {
            let rr = payload
                .get("round_record")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Object(normalize_handoff_round(&rr)))
        }

        // ---- turn_initiation ----
        "initiation.is_nonhuman_notice" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(is_nonhuman_notice(text)))
        }
        "initiation.resolve_initiator" => {
            let msg = payload.get("message").unwrap_or(&Value::Null);
            let (initiator, warn_type) = resolve_initiator(msg);
            Ok(json!({"initiator": initiator, "warnType": warn_type}))
        }
        "initiation.resolve_turn_initiator" => {
            let turn = payload.get("turn").unwrap_or(&Value::Null);
            Ok(Value::String(resolve_turn_initiator(turn)))
        }
        "initiation.steer_author_turn" => {
            let author = payload
                .get("author")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(steer_author_turn(&author))
        }
        "initiation.steered_input_turn" => {
            let turn = payload.get("turn").unwrap_or(&Value::Null);
            let steer_id = payload
                .get("steer_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            steered_input_turn(turn, steer_id)
        }
        "initiation.check_require_human_turn" => {
            let turn = payload.get("turn").unwrap_or(&Value::Null);
            let has_user_id = payload
                .get("has_user_id")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let needs_fwd = check_require_human_turn(turn, has_user_id)?;
            Ok(json!({"needsForwardedVerify": needs_fwd}))
        }

        // ---- turn_image_transport ----
        "turn_image.legacy_payload_desc" => {
            let image = payload.get("image").unwrap_or(&Value::Null);
            Ok(match legacy_turn_image_payload_desc(image) {
                Some(d) => json!({
                    "sourceField": d.source_field,
                    "encodedStart": d.encoded_start,
                    "encodedLength": d.encoded_length,
                    "mediaType": d.media_type,
                }),
                None => Value::Null,
            })
        }

        // ---- turn_trace_contract ----
        "trace.compact_document" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let src = payload.get("source");
            let max_bytes = opt_usize(payload, "max_persisted_bytes", TRACE_MAX_PERSISTED_BYTES);
            Ok(Value::Object(compact_trace_document_with_budget(
                doc, src, max_bytes,
            )))
        }
        "trace.append_client_observation" => {
            let trace = payload.get("timing_trace").unwrap_or(&Value::Null);
            let obs = payload.get("observation").unwrap_or(&Value::Null);
            let task_id = payload
                .get("task_id")
                .map(|v| {
                    if v.is_null() {
                        String::new()
                    } else {
                        py_str(v)
                    }
                })
                .unwrap_or_default();
            let attempt_id = payload
                .get("attempt_id")
                .map(|v| {
                    if v.is_null() {
                        String::new()
                    } else {
                        py_str(v)
                    }
                })
                .unwrap_or_default();
            let recorded_at_ms = payload
                .get("recorded_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let (doc, inserted) =
                append_client_trace_observation(trace, obs, &task_id, &attempt_id, recorded_at_ms)?;
            Ok(json!({"trace": Value::Object(doc), "inserted": inserted}))
        }
        "trace.merge_client_evidence" => {
            let server = payload.get("server_trace").unwrap_or(&Value::Null);
            let receipt = payload.get("receipt_trace").unwrap_or(&Value::Null);
            let task_id = payload
                .get("task_id")
                .map(|v| {
                    if v.is_null() {
                        String::new()
                    } else {
                        py_str(v)
                    }
                })
                .unwrap_or_default();
            Ok(Value::Object(merge_client_trace_evidence(
                server, receipt, &task_id,
            )))
        }
        "trace.sanitize_value" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let depth = opt_usize(payload, "depth", 0);
            Ok(sanitize_trace_value(val, depth))
        }
        "trace.bounded_rows" => {
            let rows = payload.get("rows");
            let max_rows = opt_usize(payload, "maximum", 0);
            let keep_recent = payload
                .get("keep_recent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (clean, dropped) = bounded_trace_rows(rows, max_rows, keep_recent);
            Ok(json!({"rows": clean, "dropped": dropped}))
        }

        // ---- turn_activity_timeline ----
        "timeline.normalize" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            Ok(normalize_activity_timeline(raw).unwrap_or(Value::Null))
        }
        "timeline.normalize_entry" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            Ok(normalize_entry(raw)
                .map(Value::Object)
                .unwrap_or(Value::Null))
        }
        "timeline.eviction_index" => {
            let entries: Vec<Map<String, Value>> = payload
                .get("entries")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
                .unwrap_or_default();
            Ok(Value::from(eviction_index(&entries)))
        }
        "timeline.fold" => {
            let prev = payload.get("previous").unwrap_or(&Value::Null);
            let raw_event = payload.get("raw_event").unwrap_or(&Value::Null);
            let task = payload.get("task").unwrap_or(&Value::Null);
            let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            let res = fold_activity_timeline(prev, raw_event, task, now_ms);
            Ok(json!({
                "timeline": res.timeline.unwrap_or(Value::Null),
                "taskLastLlmRound": res.task_last_llm_round,
            }))
        }
        "timeline.capture_compaction_boundary" => {
            let raw_event = payload.get("raw_event").unwrap_or(&Value::Null);
            let task = payload.get("task").unwrap_or(&Value::Null);
            Ok(Value::Object(capture_compaction_boundary(raw_event, task)))
        }
        "timeline.compaction_attribution" => {
            let receipt = payload.get("receipt").unwrap_or(&Value::Null);
            let observed = payload.get("observed_calls");
            Ok(Value::Object(compaction_attribution_from_receipt(
                receipt, observed,
            )))
        }

        // ---- turn_projection_patch ----
        "projection.build_turn_ctx_snapshot" => {
            let empty = Map::new();
            let cfg = payload
                .get("task_config")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(build_turn_ctx_snapshot(cfg).unwrap_or(Value::Null))
        }
        "projection.with_turn_context_snapshot" => {
            let proj = payload.get("projection").unwrap_or(&Value::Null);
            let cfg = payload.get("config").unwrap_or(&Value::Null);
            let (val, changed) = with_turn_context_snapshot(proj, cfg);
            Ok(json!({"value": val, "changed": changed}))
        }
        "projection.translation_state" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            Ok(projection_translation_state(raw))
        }
        "projection.normalize_document" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            let cmd_lim = opt_usize(payload, "bg_command_limit", BG_COMMAND_MAX_LEN);
            let prev_lim = opt_usize(payload, "bg_preview_limit", BG_RESULT_PREVIEW_MAX_LEN);
            Ok(normalize_projection_document(raw, cmd_lim, prev_lim))
        }
        "projection.is_text_patch" => {
            let patch = payload.get("patch").unwrap_or(&Value::Null);
            Ok(Value::Bool(is_text_projection_patch(patch)))
        }
        "projection.build_patch" => {
            let before = payload.get("before").unwrap_or(&Value::Null);
            let after = payload.get("after").unwrap_or(&Value::Null);
            let base_rev = payload
                .get("base_revision")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let target_rev = payload
                .get("target_revision")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(build_projection_patch(before, after, base_rev, target_rev))
        }
        "projection.apply_patch" => {
            let proj = payload.get("projection").unwrap_or(&Value::Null);
            let patch = payload.get("raw_patch").unwrap_or(&Value::Null);
            apply_projection_patch(proj, patch)
        }

        // ---- turn_projection_segments ----
        "segments.stable_prepare" => {
            let raw = payload.get("raw_projection").unwrap_or(&Value::Null);
            let actor = payload
                .get("actor")
                .and_then(Value::as_str)
                .unwrap_or("assistant");
            let status = payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let has_notes = payload
                .get("has_injected_notes")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(stable_segments_prepare(raw, actor, status, has_notes))
        }
        "segments.stable_finalize" => {
            let proj = payload.get("projection").unwrap_or(&Value::Null);
            let segs = payload.get("segments").unwrap_or(&Value::Null);
            let actor = payload
                .get("actor")
                .and_then(Value::as_str)
                .unwrap_or("assistant");
            let status = payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let reserved: Vec<String> = payload
                .get("reserved_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let run_sync = payload
                .get("run_sync")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(stable_segments_finalize(
                proj, segs, actor, status, &reserved, run_sync,
            ))
        }
        "segments.without_provider_replay" => {
            let proj = payload.get("projection").unwrap_or(&Value::Null);
            let (val, changed) = projection_without_provider_replay(proj);
            Ok(json!({"value": val, "changed": changed}))
        }
        "segments.turn_without_provider_replay" => {
            let turn = payload.get("turn").unwrap_or(&Value::Null);
            let (val, changed) = turn_without_provider_replay(turn);
            Ok(json!({"value": val, "changed": changed}))
        }
        "segments.patch_without_provider_replay" => {
            let patch = payload.get("patch").unwrap_or(&Value::Null);
            let (val, changed) = projection_patch_without_provider_replay(patch);
            Ok(json!({"value": val, "changed": changed}))
        }
        "segments.change_without_provider_replay" => {
            let change = payload.get("change").unwrap_or(&Value::Null);
            let (val, changed) = change_without_provider_replay(change);
            Ok(json!({"value": val, "changed": changed}))
        }
        "segments.with_reference_tool_segments" => {
            let proj = payload.get("stable_projection").unwrap_or(&Value::Null);
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
            let (val, changed) = projection_with_reference_tool_segments(proj, status);
            Ok(json!({"value": val, "changed": changed}))
        }
        "segments.with_restored_browser_evidence" => {
            let proj = payload.get("projection").unwrap_or(&Value::Null);
            let auth = payload.get("authority").unwrap_or(&Value::Null);
            let (val, changed) = projection_with_restored_browser_evidence(proj, auth);
            Ok(json!({"value": val, "changed": changed}))
        }
        "segments.turns_with_referenced_projection_fields" => {
            let turns = payload.get("stable_turns").unwrap_or(&Value::Null);
            let (out_turns, refs) = turns_with_referenced_projection_fields(turns);
            Ok(json!({"turns": out_turns, "references": Value::Object(refs)}))
        }
        "segments.turns_with_shared_tool_documents" => {
            let turns = payload.get("stable_turns").unwrap_or(&Value::Null);
            let (out_turns, docs) = turns_with_shared_tool_documents(turns);
            Ok(json!({"turns": out_turns, "sharedDocuments": Value::Object(docs)}))
        }
        "segments.turns_with_lazy_legacy_images" => {
            let turns = payload.get("turns").unwrap_or(&Value::Null);
            let conv_id = payload.get("conversation_id").unwrap_or(&Value::Null);
            let scope = payload
                .get("owner_cache_scope")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(turns_with_lazy_legacy_images(turns, conv_id, scope))
        }
        "timeline.helper" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let args = payload.get("args").unwrap_or(&Value::Null);
            timeline_helper_dispatch(name, args)
        }
        "projection.helper" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let args = payload.get("args").unwrap_or(&Value::Null);
            projection_helper_dispatch(name, args)
        }
        "segments.helper" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let args = payload.get("args").unwrap_or(&Value::Null);
            segments_helper_dispatch(name, args)
        }

        // ---- cost & request_quotes ----
        "cost.accumulate_usage" => {
            let mut total = payload
                .get("total")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let usage = payload.get("usage").unwrap_or(&Value::Null);
            accumulate_usage_into(&mut total, usage);
            Ok(Value::Object(total))
        }
        "cost.normalize_usage" => {
            let ca = payload.get("key_aliases").and_then(Value::as_object);
            let cn = payload.get("nested_aliases").and_then(Value::as_object);
            Ok(Value::Object(normalize_usage_custom(
                payload.get("usage").unwrap_or(&Value::Null),
                ca,
                cn,
            )))
        }
        "cost.responses_input_usage_evidence" => Ok(Value::Object(responses_input_usage_evidence(
            payload.get("response").unwrap_or(&Value::Null),
        ))),
        "cost.reported_responses_input_usage" => Ok(reported_responses_input_usage(
            payload.get("usage").unwrap_or(&Value::Null),
        )
        .map(Value::Object)
        .unwrap_or(Value::Null)),
        "cost.is_responses_usage" => Ok(Value::Bool(is_responses_usage(
            payload.get("usage").unwrap_or(&Value::Null),
        ))),
        "cost.observed_cache_read" => Ok(observed_cache_read(
            payload.get("usage").unwrap_or(&Value::Null),
        )
        .map(Value::from)
        .unwrap_or(Value::Null)),
        "cost.canonicalize_usage_cache_keys" => Ok(canonicalize_usage_cache_keys(
            payload.get("usage").unwrap_or(&Value::Null),
        )),
        "cost.usage_cache_convention" => Ok(Value::String(
            usage_cache_convention(payload.get("usage").unwrap_or(&Value::Null)).to_owned(),
        )),
        "cost.split_input_tokens" => {
            let (unc, tot) = split_input_tokens(payload.get("usage").unwrap_or(&Value::Null));
            Ok(json!([unc, tot]))
        }
        "cost.observed_usage_totals" => {
            let req = payload
                .get("require_valid_cache")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (tot, comp) =
                observed_usage_totals(payload.get("usage").unwrap_or(&Value::Null), req);
            Ok(json!([tot, comp]))
        }
        "cost.validate_reported_usage_counters" => {
            validate_reported_usage_counters(payload.get("usage").unwrap_or(&Value::Null))?;
            Ok(Value::Null)
        }
        "cost.billable_usage_evidence" => Ok(Value::Object(billable_usage_evidence(
            payload.get("usage").unwrap_or(&Value::Null),
        ))),
        "cost.synthesize_usage" => {
            let gi = |k: &str| payload.get(k).and_then(Value::as_i64).unwrap_or(0);
            Ok(Value::Object(synthesize_usage(
                gi("input_tokens"),
                gi("output_tokens"),
                gi("cache_read_tokens"),
                gi("cache_write_tokens"),
                gi("reasoning_tokens"),
            )))
        }
        "cost.merge_usage_totals" => Ok(Value::Object(merge_usage_totals(
            payload.get("base").unwrap_or(&Value::Null),
            payload.get("extra").unwrap_or(&Value::Null),
        ))),
        "cost.cache_write_1h_tokens" => {
            let cw = payload
                .get("cache_write")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(Value::from(cache_write_1h_tokens(
                payload.get("usage").unwrap_or(&Value::Null),
                cw,
            )))
        }
        "cost.compute_cost" => {
            let usage = payload.get("usage").unwrap_or(&Value::Null);
            let model_id = payload
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let provider_id = payload.get("provider_id").and_then(Value::as_str);
            let resolved = payload.get("resolved_pricing").and_then(Value::as_object);
            let empty_pd = Map::new();
            let pricing_data = payload
                .get("pricing_data")
                .and_then(Value::as_object)
                .unwrap_or(&empty_pd);
            let is_claude = payload
                .get("is_claude")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let unrounded = payload
                .get("unrounded_cny_components")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(compute_cost(
                usage,
                model_id,
                provider_id,
                resolved,
                pricing_data,
                is_claude,
                unrounded,
            )
            .map(Value::Object)
            .unwrap_or(Value::Null))
        }
        "cost.py_round" => {
            let val = payload.get("value").and_then(Value::as_f64).unwrap_or(0.0);
            let places = payload.get("places").and_then(Value::as_i64).unwrap_or(4) as i32;
            Ok(json!(py_round(val, places)))
        }
        "quotes.receipt_identity" => {
            Ok(receipt_identity(payload.get("row").unwrap_or(&Value::Null)).unwrap_or(Value::Null))
        }
        "quotes.usage_population" => {
            let sparse = payload
                .get("sparse")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(
                usage_population(payload.get("usage").unwrap_or(&Value::Null), sparse)
                    .map(Value::Object)
                    .unwrap_or(Value::Null),
            )
        }
        "quotes.merge_usage_observations" => {
            let mut target = payload
                .get("target")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let usage = payload.get("usage").unwrap_or(&Value::Null);
            let mut conflicts: std::collections::HashSet<Vec<String>> = payload
                .get("conflicts")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_array)
                        .map(|p| {
                            p.iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .collect()
                })
                .unwrap_or_default();
            let path: Vec<String> = payload
                .get("path")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            merge_usage_observations(&mut target, usage, &mut conflicts, &path);
            let mut clist: Vec<Vec<String>> = conflicts.into_iter().collect();
            clist.sort();
            Ok(json!({"target": Value::Object(target), "conflicts": clist}))
        }
        "quotes.has_complete_price" => Ok(Value::Bool(has_complete_price(
            payload.get("quote").unwrap_or(&Value::Null),
        ))),
        "quotes.component_amount" => Ok(json!(component_amount(
            payload.get("quote").unwrap_or(&Value::Null)
        )?)),
        "quotes.has_receipt_evidence" => Ok(Value::Bool(has_receipt_evidence(
            payload.get("rounds").unwrap_or(&Value::Null),
        ))),
        "quotes.evidence_observe" => Ok(Value::Object(evidence_observe(
            payload.get("state").unwrap_or(&Value::Null),
            payload.get("rounds").unwrap_or(&Value::Null),
        ))),
        "quotes.evidence_take" => {
            let excl = payload
                .get("exclude_anonymous_usage")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Value::Object(evidence_take(
                payload.get("state").unwrap_or(&Value::Null),
                payload.get("rounds").unwrap_or(&Value::Null),
                excl,
            )?))
        }
        "quotes.fold_stored_quotes" => {
            let rounds = payload.get("rounds").unwrap_or(&Value::Null);
            let usage = payload.get("usage").unwrap_or(&Value::Null);
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let provider = payload.get("provider").and_then(Value::as_str);
            fold_stored_quotes(rounds, usage, model, provider)
        }

        // ---- trajectory, flags, dispatch_stats, subscription_quota, usage_tracker, context_telemetry ----
        "traj.coerce_text" => Ok(Value::String(coerce_text(payload.get("content")))),
        "traj.atif_needs_reconstruct" => Ok(Value::Bool(atif_needs_reconstruct(
            payload.get("task").unwrap_or(&Value::Null),
        ))),
        "traj.flatten" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            let fmt = payload.get("fmt").and_then(Value::as_str).unwrap_or("");
            let ver = payload
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let rec = payload
                .get("reconstructed_tool_msgs")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            flatten_trajectory(task, fmt, ver, rec)
        }
        "exp_flags.normalize" => {
            let cfg = payload.get("request_config").unwrap_or(&Value::Null);
            let strict = payload
                .get("strict")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            normalize_context_experiment_flags(cfg, strict)
        }
        "exp_flags.arm" => {
            context_experiment_arm(payload.get("request_config").unwrap_or(&Value::Null))
        }
        "dispatch_stats.aggregate_quota_by_model" => Ok(aggregate_quota_by_model(
            payload.get("slots").unwrap_or(&Value::Null),
        )),
        "dispatch_stats.aggregate_endpoint_metrics" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(aggregate_endpoint_metrics(
                payload.get("slots").unwrap_or(&Value::Null),
                now,
            ))
        }
        "dispatch_stats.aggregate_model_health" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(aggregate_model_health(
                payload.get("slots").unwrap_or(&Value::Null),
                now,
            ))
        }
        "dispatch_stats.group_key_stats_by_provider" => Ok(group_key_stats_by_provider(
            payload.get("snapshot").unwrap_or(&Value::Null),
        )),
        "quota.normalize_cache_key" => Ok(Value::String(normalize_quota_cache_key(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "quota.parse_codex_usage_payload" => {
            let now = payload.get("now").and_then(Value::as_i64).unwrap_or(0);
            Ok(
                parse_codex_usage_payload(payload.get("payload").unwrap_or(&Value::Null), now)
                    .map(Value::Object)
                    .unwrap_or(Value::Null),
            )
        }
        "quota.codex_rate_limit_event_headers" => Ok(Value::Object(
            codex_rate_limit_event_headers(payload.get("event").unwrap_or(&Value::Null)),
        )),
        "quota.parse_codex_quota_headers" => {
            let now = payload.get("now").and_then(Value::as_i64).unwrap_or(0);
            let src = payload
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("response_headers");
            Ok(
                parse_codex_quota_headers(payload.get("headers").unwrap_or(&Value::Null), now, src)
                    .map(Value::Object)
                    .unwrap_or(Value::Null),
            )
        }
        "quota.add_observed_deltas" => Ok(add_observed_deltas(
            payload.get("snapshot").unwrap_or(&Value::Null),
            payload.get("previous").unwrap_or(&Value::Null),
        )),
        "quota.account_cache_key" => {
            let prov = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let acc = payload
                .get("account_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(account_quota_cache_key(prov, acc)))
        }
        "usage.bounded_label" => {
            let max_c = opt_usize(payload, "max_chars", 128);
            let empty_s = payload
                .get("empty")
                .and_then(Value::as_str)
                .unwrap_or("_anon");
            Ok(Value::String(usage_bounded_label(
                payload.get("value").unwrap_or(&Value::Null),
                max_c,
                empty_s,
            )))
        }
        "usage.retained_day" => {
            let day = payload.get("day").and_then(Value::as_str).unwrap_or("");
            let today = payload
                .get("today_iso")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(usage_retained_day(day, today)))
        }
        "usage.sanitize_days" => {
            let today = payload
                .get("today_iso")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Object(usage_sanitize_days(
                payload.get("raw_days").unwrap_or(&Value::Null),
                today,
                opt_usize(payload, "max_keys_per_day", 1024),
                opt_usize(payload, "max_models_per_key", 128),
                opt_usize(payload, "max_key_id_chars", 128),
                opt_usize(payload, "max_model_id_chars", 256),
            )))
        }
        "usage.record_day_bucket" => {
            let n_tok = payload.get("n_tokens").and_then(Value::as_i64).unwrap_or(0);
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let rc = payload
                .get("request_count")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            Ok(Value::Object(usage_record_day_bucket(
                payload.get("bucket").unwrap_or(&Value::Null),
                payload.get("key_id").unwrap_or(&Value::Null),
                n_tok,
                model,
                rc,
                opt_usize(payload, "max_keys_per_day", 1024),
                opt_usize(payload, "max_models_per_key", 128),
                opt_usize(payload, "max_key_id_chars", 128),
                opt_usize(payload, "max_model_id_chars", 256),
            )))
        }
        "usage.query_for_key" => {
            let days = payload.get("days").and_then(Value::as_i64).unwrap_or(30);
            let today = payload
                .get("today_iso")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(usage_query_for_key(
                payload.get("state").unwrap_or(&Value::Null),
                payload.get("key_id").unwrap_or(&Value::Null),
                days,
                today,
                opt_usize(payload, "max_key_id_chars", 128),
            ))
        }
        "usage.query_summary" => {
            let days = payload.get("days").and_then(Value::as_i64).unwrap_or(7);
            let today = payload
                .get("today_iso")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(usage_query_summary(
                payload.get("state").unwrap_or(&Value::Null),
                days,
                today,
            ))
        }
        "ctx_tel.validated_schema_fingerprint" => Ok(Value::String(validated_schema_fingerprint(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "ctx_tel.validated_tool_schema_token_count" => {
            let non_empty = payload
                .get("tools_nonempty")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(validated_tool_schema_token_count(
                non_empty,
                payload.get("value").unwrap_or(&Value::Null),
            )
            .map(Value::from)
            .unwrap_or(Value::Null))
        }
        "ctx_tel.estimate_tokens_cjk" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::from(estimate_tokens_cjk(text)))
        }
        "ctx_tel.build_prompt_profile_evidence" => {
            let gs = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
            let tc = payload
                .get("token_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(build_prompt_profile_evidence(
                gs("requested_profile"),
                gs("resolved_profile"),
                gs("content"),
                gs("model"),
                gs("status"),
                gs("reason"),
                tc,
            ))
        }
        "ctx_tel.prompt_profile_evidence_matches" => {
            let exp = payload
                .get("expected_profile")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(prompt_profile_evidence_matches(
                payload.get("evidence").unwrap_or(&Value::Null),
                exp,
                model,
            )))
        }

        // ---- Cluster C: network, proxy, auth ----
        "trusted_proxy.is_loopback_peer" => Ok(Value::Bool(is_loopback_peer(
            payload.get("addr").unwrap_or(&Value::Null),
        ))),
        "trusted_proxy.sign" => {
            let secret = payload.get("secret").and_then(Value::as_str).unwrap_or("");
            let peer = payload.get("peer").and_then(Value::as_str).unwrap_or("");
            let ts = payload
                .get("timestamp")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(Value::String(sign_peer(secret, peer, ts)))
        }
        "trusted_proxy.claimed_peer" => {
            let sv = |k: &str| -> Vec<String> {
                payload
                    .get(k)
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(py_str).collect())
                    .unwrap_or_default()
            };
            let secret = payload.get("secret").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(claimed_peer(
                &sv("peer_vals"),
                &sv("ts_vals"),
                &sv("proof_vals"),
                secret,
                now,
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        }
        "trusted_proxy.canonical_principal_json" => {
            let empty = Map::new();
            let doc = payload
                .get("payload")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::String(canonical_principal_json(doc)))
        }
        "trusted_proxy.encode_principal" => {
            let empty = Map::new();
            let doc = payload
                .get("payload")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::String(encode_principal(doc)))
        }
        "trusted_proxy.sign_principal" => {
            let secret = payload.get("secret").and_then(Value::as_str).unwrap_or("");
            let enc = payload
                .get("encoded_principal")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ts = payload
                .get("timestamp")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(Value::String(sign_principal(secret, enc, ts)))
        }
        "trusted_proxy.verify_principal_claim" => {
            let sv = |k: &str| -> Vec<String> {
                payload
                    .get(k)
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(py_str).collect())
                    .unwrap_or_default()
            };
            let secret = payload.get("secret").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let res = verify_principal_claim(
                &sv("encoded_vals"),
                &sv("ts_vals"),
                &sv("proof_vals"),
                secret,
                now,
                &sv("allowed_scopes"),
            )?;
            Ok(res.map(Value::Object).unwrap_or(Value::Null))
        }
        "priv_hosts.normalize" => Ok(Value::String(normalize_private_host(
            payload.get("value").unwrap_or(&Value::Null),
        )?)),
        "priv_hosts.sanitize_store" => Ok(Value::Array(sanitize_private_hosts_store(
            payload.get("store").unwrap_or(&Value::Null),
        ))),
        "auth_src.normalize_domain" => Ok(Value::String(normalize_domain(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "auth_src.host_matches" => {
            let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
            let domain = payload.get("domain").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(host_matches_domain(host, domain)))
        }
        "auth_src.cookies_from_fields" => {
            let domain = payload.get("domain").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Array(cookies_from_fields(
                payload.get("fields").unwrap_or(&Value::Null),
                domain,
            )))
        }
        "auth_src.parse_cookie_header" => {
            let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
            let domain = payload.get("domain").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Array(parse_cookie_header(raw, domain)))
        }
        "auth_src.cookies_from_storage_state" => {
            let domain = payload.get("domain").and_then(Value::as_str);
            Ok(Value::Array(cookies_from_storage_state(
                payload.get("state").unwrap_or(&Value::Null),
                domain,
            )))
        }
        "auth_src.missing_required_fields" => Ok(json!(missing_required_fields(
            payload.get("cookies").unwrap_or(&Value::Null),
            payload.get("fields").unwrap_or(&Value::Null),
        ))),
        "auth_src.validate_fields" => {
            let strat = payload.get("access_strategy").and_then(Value::as_str);
            let fields = payload.get("fields").filter(|v| !v.is_null());
            let res = validate_auth_source_fields(strat, fields)?;
            Ok(res.map(Value::Array).unwrap_or(Value::Null))
        }
        "auth_src.redact_row" => {
            let empty = Map::new();
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let spec = payload
                .get("spec")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::Object(redact_auth_source_row(row, spec)))
        }
        "auth_src.with_spec" => {
            let empty = Map::new();
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let spec = payload
                .get("spec")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::Object(with_spec_auth_source_row(row, spec)))
        }
        "netpath.bounded_probe_interval" => {
            let def = payload
                .get("default")
                .and_then(Value::as_f64)
                .unwrap_or(180.0);
            Ok(json!(netpath_bounded_probe_interval(
                payload.get("value").unwrap_or(&Value::Null),
                def,
            )))
        }
        "netpath.is_ip_literal" => {
            let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(netpath_is_ip_literal(host)))
        }
        "netpath.is_exempt_host" => {
            let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(netpath_is_exempt_host(host)))
        }
        "netpath.reevaluate" => {
            let mut st = payload
                .get("state")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let have_proxy = payload
                .get("have_proxy")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let tr = netpath_reevaluate(&mut st, have_proxy, now);
            Ok(json!({
                "state": Value::Object(st),
                "transition": tr.map(|(a, b, c, d)| json!([a, b, c, d])),
            }))
        }
        "netpath.record_outcome" => {
            let st = payload.get("state").unwrap_or(&Value::Null);
            let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let lat = payload.get("latency_ms").and_then(Value::as_f64);
            let path = payload.get("path").and_then(Value::as_str);
            let pint = payload.get("probe_interval").and_then(Value::as_f64);
            let have_proxy = payload
                .get("have_proxy")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let base_p = payload
                .get("base_probe_interval")
                .and_then(Value::as_f64)
                .unwrap_or(180.0);
            let max_p = payload
                .get("probe_max_interval")
                .and_then(Value::as_f64)
                .unwrap_or(3600.0);
            Ok(netpath_record_outcome(
                st, ok, lat, path, pint, have_proxy, now, base_p, max_p,
            ))
        }
        "netpath.restored_timestamp" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let latest = payload.get("latest").and_then(Value::as_f64);
            Ok(json!(netpath_restored_timestamp(
                payload.get("value"),
                now,
                latest,
            )))
        }
        "netpath.load_states" => {
            let existing: Vec<String> = payload
                .get("existing_hosts")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let ver = payload
                .get("store_version")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            Ok(Value::Array(netpath_load_states(
                payload.get("payload").unwrap_or(&Value::Null),
                &existing,
                now,
                ver,
            )))
        }
        "netpath.status_summary" => {
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(netpath_status_summary(
                payload.get("states").unwrap_or(&Value::Null),
                enabled,
            ))
        }
        "proxy.is_subscription_host" => {
            let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(is_subscription_host(host)))
        }
        "proxy.sanitize_pool" => Ok(sanitize_proxy_pool(
            payload.get("raw_list").unwrap_or(&Value::Null),
        )),
        "proxy.inject_credential" => {
            let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
            let cred = payload
                .get("credential")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(inject_proxy_credential(url, cred)
                .map(Value::String)
                .unwrap_or(Value::Null))
        }
        "proxy.pool_note_outcome" => {
            let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let lat = payload.get("latency_ms").and_then(Value::as_f64);
            let now = payload
                .get("now_mono")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Ok(pool_note_outcome_update(
                payload.get("health"),
                ok,
                lat,
                now,
            ))
        }
        "proxy.host_matches_bypass" => {
            let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(host_matches_bypass(
                host,
                payload.get("patterns").unwrap_or(&Value::Null),
            )))
        }
        "proxy.sanitize_bypass_domains" => Ok(sanitize_bypass_domains(
            payload.get("raw_list").unwrap_or(&Value::Null),
        )),
        "proxy.scrub_secret" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let secrets: Vec<String> = payload
                .get("secrets")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::String(scrub_secret(text, &secrets)))
        }
        "proxy.describe_route" => {
            let gs = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
            let gb = |k: &str| payload.get(k).and_then(Value::as_bool).unwrap_or(false);
            Ok(describe_proxy_route(
                gs("host"),
                gs("explicit_proxy"),
                gs("pool_id_for_host"),
                gb("always_bypass"),
                gb("registered_bypass"),
                gb("configured_bypass"),
                gb("env_bypassed"),
                gb("proxies_no_proxy"),
                gb("async_resolved"),
                gb("env_proxy_present"),
            ))
        }
        "net_routes.origin_key" => {
            let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(origin_key(url)))
        }
        "net_routes.rank_route_ids" => {
            let pref = payload
                .get("preferred")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(rank_route_ids(
                payload.get("routes").unwrap_or(&Value::Null),
                payload.get("health").unwrap_or(&Value::Null),
                pref,
            ))
        }
        "net_routes.status_summary" => Ok(network_routes_status_summary(
            payload.get("status").unwrap_or(&Value::Null),
        )),
        "net_routes.export_fabric_observations" => {
            let node = payload
                .get("home_node_id")
                .and_then(Value::as_str)
                .unwrap_or("home");
            let ttl = payload
                .get("ttl_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(300.0);
            let now_mono = payload
                .get("now_mono")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let now_wall = payload
                .get("now_wall")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Ok(Value::Array(export_fabric_observations(
                payload.get("health_rows").unwrap_or(&Value::Null),
                node,
                ttl,
                now_mono,
                now_wall,
            )))
        }
        "relay.merge_settings" => {
            let eb = payload.get("env_billing").and_then(Value::as_bool);
            let em = payload.get("env_model").and_then(Value::as_bool);
            Ok(merge_relay_settings(
                payload.get("raw_file").unwrap_or(&Value::Null),
                eb,
                em,
            ))
        }

        // ---- Cluster E: lifecycle_approval ----
        "la.validate_document" => {
            let doc = la_validate_document(payload.get("data").unwrap_or(&Value::Null))?;
            Ok(Value::Object(doc))
        }
        "la.sweep_expired" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_sweep_expired_doc(payload.get("data").unwrap_or(&Value::Null), now)
        }
        "la.record_restart_preparation" => {
            let aid = payload
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_record_restart_preparation(
                payload.get("data").unwrap_or(&Value::Null),
                aid,
                payload.get("progress").unwrap_or(&Value::Null),
                now,
            )
        }
        "la.record_restart_outcome" => {
            let aid = payload
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_record_restart_outcome(
                payload.get("data").unwrap_or(&Value::Null),
                aid,
                payload.get("outcome").unwrap_or(&Value::Null),
                now,
            )
        }
        "la.latest_restart_failure" => {
            let since = payload.get("since").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(la_latest_restart_failure(
                payload.get("records").unwrap_or(&Value::Null),
                since,
            ))
        }
        "la.create_request_mut" => {
            let rid = payload
                .get("record_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let ttl = payload
                .get("pending_ttl_sec")
                .and_then(Value::as_f64)
                .unwrap_or(1800.0);
            la_create_request_mut(
                payload.get("data").unwrap_or(&Value::Null),
                rid,
                action,
                payload.get("origin").unwrap_or(&Value::Null),
                now,
                ttl,
            )
        }
        "la.require_human_provenance" => {
            let m = la_require_human_provenance(payload.get("provenance").unwrap_or(&Value::Null))?;
            Ok(Value::Object(m))
        }
        "la.provenance_assurance" => Ok(Value::String(
            la_provenance_assurance(payload.get("provenance").unwrap_or(&Value::Null)).into(),
        )),
        "la.decide_mut" => {
            let aid = payload
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let approved = payload
                .get("approved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let ttl = payload
                .get("approved_ttl_sec")
                .and_then(Value::as_f64)
                .unwrap_or(600.0);
            la_decide_mut(
                payload.get("data").unwrap_or(&Value::Null),
                aid,
                approved,
                payload.get("human").unwrap_or(&Value::Null),
                now,
                ttl,
            )
        }
        "la.list_records" => {
            let status = payload.get("status").and_then(Value::as_str);
            let action = payload.get("action").and_then(Value::as_str);
            let limit = opt_usize(payload, "limit", 50);
            Ok(Value::Array(la_list_records(
                payload.get("records").unwrap_or(&Value::Null),
                status,
                action,
                limit,
            )))
        }
        "la.validate_token" => {
            let aid = payload
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(la_validate_token(
                payload.get("records").unwrap_or(&Value::Null),
                aid,
                action,
                now,
            ))
        }
        "la.consume_mut" => {
            let aid = payload
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_consume_mut(
                payload.get("data").unwrap_or(&Value::Null),
                aid,
                action,
                now,
            )
        }
        "la.consume_any_mut" => {
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_consume_any_mut(payload.get("data").unwrap_or(&Value::Null), action, now)
        }
        "la.cooldown_remaining" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let cd = payload
                .get("cooldown_sec")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let a = la_cooldown_remaining(payload.get("approval_last"), now, cd);
            let b = la_cooldown_remaining(payload.get("legacy_last"), now, cd);
            Ok(Value::from(a.max(b)))
        }
        "la.stamp_restart_mut" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let pid = payload.get("pid").and_then(strict_int).unwrap_or(0);
            la_stamp_restart_mut(payload.get("data").unwrap_or(&Value::Null), now, pid)
        }
        "la.rollback_restart_stamp_mut" => {
            let pid = payload.get("pid").and_then(strict_int).unwrap_or(0);
            la_rollback_restart_stamp_mut(payload.get("data").unwrap_or(&Value::Null), pid)
        }
        "la.consume_restart_mut" => {
            let aid = payload
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let pid = payload.get("pid").and_then(strict_int).unwrap_or(0);
            let cd = payload
                .get("cooldown_sec")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            la_consume_restart_mut(
                payload.get("data").unwrap_or(&Value::Null),
                aid,
                now,
                pid,
                cd,
                payload.get("legacy_last"),
                payload.get("notice"),
            )
        }
        "la.record_operator_pass_mut" => {
            let rid = payload
                .get("record_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_record_operator_pass_mut(
                payload.get("data").unwrap_or(&Value::Null),
                rid,
                action,
                payload.get("provenance").unwrap_or(&Value::Null),
                now,
            )
        }
        "la.delegation_coverage" => Ok(Value::String(
            la_delegation_coverage(payload.get("record").unwrap_or(&Value::Null)).into(),
        )),
        "la.covered_scopes" => Ok(json!(la_covered_scopes(
            payload.get("record").unwrap_or(&Value::Null)
        ))),
        "la.validate_router_identity" => {
            let is_req = payload
                .get("is_requester")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let what = payload.get("what").and_then(Value::as_str).unwrap_or("");
            let kinds: Vec<String> = payload
                .get("kinds")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_else(|| vec!["global_router".into()]);
            let m = la_validate_router_identity(
                payload.get("value").unwrap_or(&Value::Null),
                is_req,
                what,
                &kinds,
            )?;
            Ok(Value::Object(m))
        }
        "la.delegation_view" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            la_delegation_view(payload.get("data").unwrap_or(&Value::Null), owner)
        }
        "la.set_delegation_mut" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let granted = payload
                .get("granted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_set_delegation_mut(
                payload.get("data").unwrap_or(&Value::Null),
                owner,
                granted,
                payload.get("grantee"),
                payload.get("actor").unwrap_or(&Value::Null),
                now,
            )
        }
        "la.check_delegation_doc" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
            la_check_delegation_doc(payload.get("data").unwrap_or(&Value::Null), owner, scope)
        }
        "la.delegated_action_id" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let conv = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
            let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(la_delegated_action_id(
                owner, conv, scope, key,
            )))
        }
        "la.observed_restart" => {
            let boot_ts = payload
                .get("boot_ts")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let boot_id = payload.get("boot_id").and_then(Value::as_str).unwrap_or("");
            let served = payload
                .get("worker_served_since")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(la_observed_restart(
                payload.get("accepted").unwrap_or(&Value::Null),
                payload.get("outcome").unwrap_or(&Value::Null),
                boot_ts,
                boot_id,
                served,
            ))
        }
        "la.parse_blackouts" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let rows = la_parse_blackouts(
                payload.get("windows").unwrap_or(&Value::Null),
                payload.get("declared_by").unwrap_or(&Value::Null),
                now,
            )?;
            Ok(Value::Array(rows))
        }
        "la.restart_blackouts" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(Value::Array(la_restart_blackouts(
                payload.get("data").unwrap_or(&Value::Null),
                owner,
                now,
            )?))
        }
        "la.check_restart_admission" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let alive: HashSet<String> = payload
                .get("alive_holders")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let restarting: HashSet<String> = payload
                .get("restarting_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            la_check_restart_admission(
                payload.get("data").unwrap_or(&Value::Null),
                owner,
                now,
                &alive,
                &restarting,
            )
        }
        "la.begin_delegated_action_mut" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let aid = payload
                .get("action_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
            let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let alive: HashSet<String> = payload
                .get("alive_holders")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let restarting: HashSet<String> = payload
                .get("restarting_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            la_begin_delegated_action_mut(
                payload.get("data").unwrap_or(&Value::Null),
                owner,
                aid,
                payload.get("requester").unwrap_or(&Value::Null),
                scope,
                reason,
                payload.get("trigger").unwrap_or(&Value::Null),
                payload.get("target").unwrap_or(&Value::Null),
                now,
                payload.get("holder").unwrap_or(&Value::Null),
                &alive,
                &restarting,
            )
        }
        "la.record_delegated_refusal_mut" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let aid = payload
                .get("action_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
            let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
            let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_record_delegated_refusal_mut(
                payload.get("data").unwrap_or(&Value::Null),
                owner,
                aid,
                payload.get("requester").unwrap_or(&Value::Null),
                scope,
                reason,
                payload.get("trigger").unwrap_or(&Value::Null),
                payload.get("target").unwrap_or(&Value::Null),
                code,
                detail,
                now,
            )
        }
        "la.settle_delegated_action_mut" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let aid = payload
                .get("action_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
            let code = payload.get("code").and_then(Value::as_str);
            let detail = payload.get("detail").and_then(Value::as_str);
            let from_status = payload.get("from_status").and_then(Value::as_str);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_settle_delegated_action_mut(
                payload.get("data").unwrap_or(&Value::Null),
                owner,
                aid,
                status,
                code,
                detail,
                from_status,
                now,
            )
        }
        "la.accept_delegated_restart_mut" => {
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            let aid = payload
                .get("action_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let interrupted: Vec<String> = payload
                .get("interrupted")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            let old_code = payload.get("old_code").cloned().unwrap_or(Value::Null);
            let preparation = payload.get("preparation").cloned().unwrap_or(Value::Null);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let pid = payload.get("pid").and_then(strict_int).unwrap_or(0);
            let cd = payload
                .get("cooldown_sec")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            la_accept_delegated_restart_mut(
                payload.get("data").unwrap_or(&Value::Null),
                owner,
                aid,
                interrupted,
                old_code,
                preparation,
                now,
                pid,
                cd,
                payload.get("legacy_last"),
            )
        }
        "la.restart_notices_filter" => {
            let states: Vec<String> = payload
                .get("states")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(la_restart_notices_filter(
                payload.get("data").unwrap_or(&Value::Null),
                &states,
            )?))
        }
        "la.note_restart_notice_mut" => {
            let rid = payload
                .get("restart_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_note_restart_notice_mut(
                payload.get("data").unwrap_or(&Value::Null),
                rid,
                payload.get("facts").unwrap_or(&Value::Null),
                now,
            )
        }
        "la.claim_restart_notice_mut" => {
            let rid = payload
                .get("restart_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let conv = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cmd = payload
                .get("command_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_claim_restart_notice_mut(
                payload.get("data").unwrap_or(&Value::Null),
                rid,
                payload.get("outcome").unwrap_or(&Value::Null),
                text,
                conv,
                cmd,
                now,
            )
        }
        "la.finish_restart_notice_mut" => {
            let rid = payload
                .get("restart_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
            let disp = payload.get("disposition").and_then(Value::as_str);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            la_finish_restart_notice_mut(
                payload.get("data").unwrap_or(&Value::Null),
                rid,
                state,
                disp,
                payload.get("outcome"),
                now,
            )
        }
        "la.parse_and_merge_history" => {
            let hist = payload.get("history_text").and_then(Value::as_str);
            let owner = payload.get("owner").and_then(strict_int).unwrap_or(0);
            la_parse_and_merge_history(
                hist,
                payload.get("doc_actions").unwrap_or(&Value::Null),
                owner,
            )
        }
        "la.filter_and_sort_actions" => {
            let req = payload.get("requester").and_then(Value::as_str);
            let scope = payload.get("scope").and_then(Value::as_str);
            let status = payload.get("status").and_then(Value::as_str);
            let since = payload.get("since").and_then(Value::as_f64);
            Ok(Value::Array(la_filter_and_sort_actions(
                payload.get("records").unwrap_or(&Value::Null),
                req,
                scope,
                status,
                since,
            )))
        }
        "la.detect_lifecycle_calls" => Ok(json!(la_detect_lifecycle_calls(
            payload.get("toolrounds").unwrap_or(&Value::Null)
        ))),

        // ---- Cluster E: observability ----
        "obs.bounded" => {
            let fb = payload
                .get("fallback")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let lim = payload.get("limit").and_then(strict_int).unwrap_or(96);
            Ok(Value::String(obs_bounded(
                payload.get("value").unwrap_or(&Value::Null),
                fb,
                lim,
            )))
        }
        "obs.normalize_route_template" => Ok(Value::String(obs_normalize_route_template(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "obs.admit_phase_identity" => Ok(Value::Object(obs_admit_phase_identity(
            payload.get("fields").unwrap_or(&Value::Null),
            payload.get("identity").unwrap_or(&Value::Null),
        ))),
        "obs.admit_phase_details" => Ok(Value::Object(obs_admit_phase_details(
            payload.get("details").unwrap_or(&Value::Null),
        ))),
        "obs.render_prometheus_lines" => Ok(json!(obs_render_prometheus_lines(
            payload.get("counters").unwrap_or(&Value::Null),
            payload.get("gauges").unwrap_or(&Value::Null),
            payload.get("histograms").unwrap_or(&Value::Null),
        ))),

        // ---- Cluster E: write_freshness ----
        "wf.turn_fingerprints" => Ok(Value::Object(wf_turn_fingerprints(
            payload.get("task").unwrap_or(&Value::Null),
        ))),
        "wf.parse_snapshot" => {
            let ver = payload
                .get("expected_version")
                .and_then(strict_int)
                .unwrap_or(1);
            let max_e = opt_usize(payload, "max_entries", 4096);
            Ok(Value::Array(wf_parse_snapshot(
                payload.get("data").unwrap_or(&Value::Null),
                ver,
                max_e,
            )))
        }

        // ---- Cluster E: background_command_delivery ----
        "bg_deliv.completion_config" => {
            let key = payload
                .get("dispatch_admission_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Object(bg_deliv_completion_config(
                payload.get("config").unwrap_or(&Value::Null),
                key,
            )))
        }
        "bg_deliv.extract_deliveries" => Ok(bg_deliv_extract_deliveries(
            payload.get("receipts").unwrap_or(&Value::Null),
        )),

        // ---- Cluster E: message_queue ----
        "mq.dispatchable_rows" => Ok(Value::Array(mq_dispatchable_rows(
            payload.get("rows").unwrap_or(&Value::Null),
        ))),
        "mq.build_user_msg" => {
            let now_ms = payload.get("now_ms").and_then(strict_int).unwrap_or(0);
            Ok(Value::Object(mq_build_user_msg(
                payload.get("payload").unwrap_or(&Value::Null),
                payload.get("pre_built"),
                now_ms,
            )))
        }

        // ---- Cluster E: raw_archive ----
        "raw_archive.pack" => {
            let req = payload
                .get("request_b64")
                .and_then(Value::as_str)
                .unwrap_or("");
            let resp = payload
                .get("response_b64")
                .and_then(Value::as_str)
                .unwrap_or("");
            let lim = opt_usize(payload, "stored_limit_bytes", 16 * 1024 * 1024);
            let comp = payload
                .get("response_complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let trunc = payload
                .get("capture_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            raw_archive_pack(req, resp, lim, comp, trunc)
        }

        // ---- Cluster D: benchmark_contract ----
        "bench.kimi_k3_price_card" => Ok(kimi_k3_price_card()),
        "bench.validate_release_task_matrix_v2" => {
            bench_validate_release_task_matrix_v2(payload.get("task_table").unwrap_or(&Value::Null))
        }
        "bench.validate_record" => {
            bench_validate_record(payload.get("record").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        }
        "bench.canonical_usage" => {
            let fmt = payload
                .get("usage_format")
                .and_then(Value::as_str)
                .unwrap_or("provider");
            Ok(Value::Object(bench_canonical_usage(
                payload.get("usage").unwrap_or(&Value::Null),
                fmt,
            )?))
        }
        "bench.public_price_cost" => {
            let fmt = payload
                .get("usage_format")
                .and_then(Value::as_str)
                .unwrap_or("provider");
            bench_public_price_cost(
                payload.get("usage").unwrap_or(&Value::Null),
                payload.get("pricing").unwrap_or(&Value::Null),
                fmt,
            )
        }
        "bench.paired_quality_interval" => {
            let cand: Vec<bool> = payload
                .get("candidate")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
                .unwrap_or_default();
            let base: Vec<bool> = payload
                .get("baseline")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
                .unwrap_or_default();
            let parse_num = |k: &str, def: f64| match payload.get(k) {
                None | Some(Value::Null) => def,
                Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
                Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
                _ => f64::NAN,
            };
            let conf = parse_num("confidence", 0.95);
            let margin = parse_num("noninferiority_margin", 0.0);
            bench_paired_quality_interval(&cand, &base, conf, margin)
        }
        "bench.acceptance_decision" => {
            let cand: Vec<bool> = payload
                .get("candidate_oracles")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
                .unwrap_or_default();
            let base: Vec<bool> = payload
                .get("baseline_oracles")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
                .unwrap_or_default();
            let margin = match payload.get("margin") {
                None | Some(Value::Null) => 0.05,
                Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
                Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
                _ => f64::NAN,
            };
            bench_acceptance_decision(
                &cand,
                &base,
                payload.get("candidate_cost").unwrap_or(&Value::Null),
                payload.get("baseline_cost").unwrap_or(&Value::Null),
                payload.get("candidate_p90").unwrap_or(&Value::Null),
                payload.get("baseline_p90").unwrap_or(&Value::Null),
                margin,
            )
        }
        "bench.acceptance_decision_v2" => {
            let crit = payload
                .get("candidate_critical_incidents")
                .and_then(strict_int)
                .unwrap_or(0);
            bench_acceptance_decision_v2(
                payload.get("candidate_by_family").unwrap_or(&Value::Null),
                payload.get("baseline_by_family").unwrap_or(&Value::Null),
                payload.get("task_table").unwrap_or(&Value::Null),
                payload.get("candidate_cost").unwrap_or(&Value::Null),
                payload.get("baseline_cost").unwrap_or(&Value::Null),
                payload.get("candidate_p90").unwrap_or(&Value::Null),
                payload.get("baseline_p90").unwrap_or(&Value::Null),
                crit,
                payload.get("judge_passes").unwrap_or(&Value::Null),
                payload.get("infra_failure_rate").unwrap_or(&Value::Null),
                payload
                    .get("max_infra_failure_rate")
                    .unwrap_or(&Value::Null),
                payload.get("adoption").unwrap_or(&Value::Null),
            )
        }
        "bench.budget_status" => {
            let spent = payload
                .get("spent_usd")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let pred = payload
                .get("predicted_remaining_usd")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let hard = payload
                .get("hard_budget_usd")
                .and_then(Value::as_f64)
                .unwrap_or(150.0);
            let pause = payload
                .get("pause_budget_usd")
                .and_then(Value::as_f64)
                .unwrap_or(130.0);
            bench_budget_status(spent, pred, hard, pause)
        }

        // ---- Cluster D: git_checkpoint_policy ----
        "gcp.normalize_checkpoint_path" => {
            let p = payload.get("path").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(gcp_normalize_checkpoint_path(p)))
        }
        "gcp.forbidden_checkpoint_paths" => {
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let pub_bound = payload
                .get("publication_bound")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!(gcp_forbidden_checkpoint_paths(&paths, pub_bound)))
        }
        "gcp.semantic_gate_paths" => {
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!(gcp_semantic_gate_paths(&paths)))
        }
        "gcp.checkpoint_harness_path" => {
            let p = payload.get("path").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(gcp_checkpoint_harness_path(p)))
        }
        "gcp.checkpoint_metadata_path" => {
            let p = payload.get("path").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(gcp_checkpoint_metadata_path(p)))
        }
        "gcp.parse_publication_refs" => {
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Object(gcp_parse_publication_refs(stdout)?))
        }

        // ---- Cluster D: integration_control ----
        "ic.safe_task" => {
            let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(ic_safe_task(tid)))
        }
        "ic.clean_origin" => Ok(Value::Object(ic_clean_origin(
            payload.get("origin").unwrap_or(&Value::Null),
        )?)),
        "ic.parse_ls_tree_estimate" => {
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            let (size, inodes) = ic_parse_ls_tree_estimate(stdout);
            Ok(json!({"size": size, "inodes": inodes}))
        }
        "ic.conflict_files_from" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(json!(ic_conflict_files_from(text)))
        }
        "ic.parse_name_status_z" => {
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            ic_parse_name_status_z(stdout)
        }
        "ic.parse_numstat" => {
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            let cap = opt_usize(payload, "cap", 200);
            Ok(ic_parse_numstat(stdout, cap))
        }
        "ic.parse_porcelain_z" => {
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            Ok(ic_parse_porcelain_z(stdout))
        }
        "ic.parse_worktree_inventory" => {
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Array(ic_parse_worktree_inventory(stdout)))
        }
        "ic.resolve_writer_task_id" => {
            let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            Ok(ic_resolve_writer_task_id(
                payload.get("rows").unwrap_or(&Value::Null),
                cid,
            ))
        }
        "ic.restore_vite_graph_plan" => {
            let cur = payload
                .get("current_stdout")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ls = payload
                .get("ls_tree_stdout")
                .and_then(Value::as_str)
                .unwrap_or("");
            let parent = payload.get("parent").and_then(Value::as_str).unwrap_or("");
            ic_restore_vite_graph_plan(cur, ls, parent)
        }

        // ---- Cluster D: linear_git_checkpoint ----
        "lgc.valid_source_ref" => {
            let v = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(lgc_valid_source_ref(v)))
        }
        "lgc.parse_changed_paths_z" => {
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            Ok(json!(lgc_parse_changed_paths_z(stdout)?))
        }
        "lgc.parse_tree_changes_z" => {
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Array(lgc_parse_tree_changes_z(stdout)))
        }
        "lgc.plan_index_publication" => {
            let diff = payload
                .get("diff_tree_stdout")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ls = payload.get("ls_files_stdout").and_then(Value::as_str);
            let oid_len = opt_usize(payload, "oid_length", 40);
            Ok(lgc_plan_index_publication(diff, ls, oid_len))
        }
        "lgc.aggregate_settlement_status" => Ok(Value::String(
            lgc_aggregate_settlement_status(payload.get("results").unwrap_or(&Value::Null))
                .to_owned(),
        )),

        // ---- Cluster F: qr ----
        "qr.is_valid_matrix" => {
            let m = qr_value_to_matrix(payload.get("matrix").unwrap_or(&Value::Null));
            Ok(Value::Bool(qr_is_valid_matrix(&m)))
        }
        "qr.detect_terminal_matrices" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(json!(qr_detect_terminal_matrices(text)))
        }
        "qr.matrix_to_png_data_uri" => {
            let m = qr_value_to_matrix(payload.get("matrix").unwrap_or(&Value::Null));
            let scale = opt_usize(payload, "scale", 6);
            let quiet = opt_usize(payload, "quiet", 4);
            Ok(Value::String(qr_matrix_to_png_data_uri(&m, scale, quiet)))
        }
        "qr.signature" => {
            let uri = payload.get("uri").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(qr_signature(uri)))
        }

        // ---- Cluster F: credentials_vault ----
        "vault.normalize_name" => {
            let raw = payload.get("name").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(vault_normalize_name(raw)?))
        }
        "vault.hint" => {
            let val = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(vault_hint(val)))
        }
        "vault.env_var_name" => {
            let entry = payload.get("entry").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(vault_env_var_name(entry)))
        }
        "vault.is_channel_entry" => Ok(Value::Bool(vault_is_channel_entry(
            payload.get("name").unwrap_or(&Value::Null),
        ))),
        "vault.meta" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            Ok(vault_meta(name, payload.get("row").unwrap_or(&Value::Null)))
        }
        "vault.entry_revision" => {
            let ct = payload.get("ct").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(vault_entry_revision(ct)))
        }
        "vault.requested_run_command_names" => Ok(json!(vault_requested_run_command_names(
            payload.get("names").unwrap_or(&Value::Null),
        )?)),
        "vault.plan_run_command_env" => vault_plan_run_command_env(
            payload.get("names").unwrap_or(&Value::Null),
            payload.get("entries").unwrap_or(&Value::Null),
        ),
        "vault.build_index" => Ok(Value::String(vault_build_index(
            payload.get("rows").unwrap_or(&Value::Null),
        ))),
        "vault.parse_pypirc_password" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(match vault_parse_pypirc_password(text) {
                Some(p) => Value::String(p),
                None => Value::Null,
            })
        }

        // ---- Cluster F: secret_envelope ----
        "secret_env.hint" => {
            let val = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(secret_env_hint(val)))
        }
        "secret_env.binding" => {
            let p = payload.get("purpose").and_then(Value::as_str).unwrap_or("");
            let r = payload
                .get("record_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Object(secret_env_binding(
                p,
                payload.get("owner_user_id").unwrap_or(&Value::Null),
                r,
            )?))
        }
        "secret_env.bound_binding" => {
            let p = payload.get("purpose").and_then(Value::as_str).unwrap_or("");
            let t = payload
                .get("tenant_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let r = payload
                .get("record_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Object(secret_env_bound_binding(
                p,
                t,
                payload.get("owner_user_id").unwrap_or(&Value::Null),
                r,
            )?))
        }
        "secret_env.verify" => {
            let kind = payload
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("secret");
            Ok(Value::String(secret_env_verify(
                payload.get("envelope").unwrap_or(&Value::Null),
                payload.get("expected").unwrap_or(&Value::Null),
                kind,
            )?))
        }

        // ---- Cluster F: jsonc & code_server_excludes ----
        "jsonc.strip" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let sq = payload
                .get("allow_single_quote")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(Value::String(jsonc_strip(text, sq)))
        }
        "jsonc.merge_exclude_dict" => Ok(jsonc_merge_exclude_dict(
            payload.get("existing").unwrap_or(&Value::Null),
            payload.get("canonical").unwrap_or(&Value::Null),
        )),
        "jsonc.merge_exclude_list" => Ok(jsonc_merge_exclude_list(
            payload.get("existing").unwrap_or(&Value::Null),
            payload.get("canonical").unwrap_or(&Value::Null),
        )),
        "jsonc.compute_merge" => Ok(jsonc_compute_merge(
            payload.get("user_settings").unwrap_or(&Value::Null),
            payload.get("canonical_source").unwrap_or(&Value::Null),
        )),

        // ---- Cluster F: model_registration ----
        "model_reg.normalize_pricing" => {
            mr_normalize_pricing(payload.get("raw").unwrap_or(&Value::Null))
        }
        "model_reg.normalize_entry" => {
            let rej = payload
                .get("reject_legacy_cost")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let inf: Option<Vec<String>> = payload
                .get("inferred_caps")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                });
            mr_normalize_entry(
                payload.get("entry").unwrap_or(&Value::Null),
                rej,
                inf.as_deref(),
            )
        }
        "model_reg.routing_cost_per_1k" => {
            let rate = payload
                .get("usd_cny_rate")
                .and_then(Value::as_f64)
                .unwrap_or(7.24);
            Ok(json!(mr_routing_cost_per_1k(
                payload.get("info").unwrap_or(&Value::Null),
                rate,
                payload.get("legacy_fallback").unwrap_or(&Value::Null),
            )?))
        }

        // ---- Cluster F: request_parser ----
        "req_parse.decode_proxy_json_value" => {
            let v = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(rp_decode_proxy_json_value(v)))
        }
        "req_parse.reject_unknown_keys" => {
            let keys: Vec<String> = payload
                .get("keys")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let exact: Vec<String> = payload
                .get("exact")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            rp_reject_unknown_keys(&keys, &exact)?;
            Ok(Value::Bool(true))
        }
        "req_parse.extract_str" => {
            let present = payload
                .get("present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let field = payload.get("field").and_then(Value::as_str).unwrap_or("");
            let required = payload
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let default = payload.get("default").and_then(Value::as_str).unwrap_or("");
            let strip = payload
                .get("strip")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let max_len = payload
                .get("max_len")
                .and_then(strict_int)
                .and_then(|n| usize::try_from(n).ok());
            let allow_empty = payload
                .get("allow_empty")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Value::String(rp_extract_str(
                present,
                payload.get("value").unwrap_or(&Value::Null),
                field,
                required,
                default,
                strip,
                max_len,
                allow_empty,
            )?))
        }
        "req_parse.extract_int" => {
            let present = payload
                .get("present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let field = payload.get("field").and_then(Value::as_str).unwrap_or("");
            let required = payload
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let min = payload.get("min").and_then(strict_int);
            let max = payload.get("max").and_then(strict_int);
            rp_extract_int(
                present,
                payload.get("value").unwrap_or(&Value::Null),
                field,
                required,
                payload.get("default").unwrap_or(&Value::Null),
                min,
                max,
            )
        }
        "req_parse.extract_bool" => {
            let present = payload
                .get("present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let field = payload.get("field").and_then(Value::as_str).unwrap_or("");
            let required = payload
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let default = payload
                .get("default")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Value::Bool(rp_extract_bool(
                present,
                payload.get("value").unwrap_or(&Value::Null),
                field,
                required,
                default,
            )?))
        }

        // ---- Cluster F: media_attachments ----
        "media.document_text_budget" => {
            let win = payload.get("window").and_then(strict_int).unwrap_or(0);
            Ok(Value::from(media_document_text_budget(win)))
        }
        "media.attachment_source_url" => {
            let aid = payload
                .get("attachment_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(media_attachment_source_url(aid)))
        }
        "media.attachment_ref" => {
            let gm = payload
                .get("guessed_mime")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(media_attachment_ref(
                payload.get("document").unwrap_or(&Value::Null),
                gm,
            ))
        }
        "media.select_bounded_chunks" => {
            let cap = opt_usize(payload, "char_cap", 0);
            let total = opt_usize(payload, "total_text_chars", 0);
            let fs = payload
                .get("from_search")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(media_select_bounded_chunks(
                payload.get("rows").unwrap_or(&Value::Null),
                cap,
                total,
                fs,
            ))
        }
        "media.format_projection_block" => {
            let index = payload.get("index").and_then(strict_int).unwrap_or(1);
            let sref = payload
                .get("stable_ref")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mode = payload
                .get("projection_mode")
                .and_then(Value::as_str)
                .unwrap_or("full");
            let inj = payload
                .get("injected_chars")
                .and_then(strict_int)
                .unwrap_or(0);
            let tot = payload
                .get("total_text_chars")
                .and_then(strict_int)
                .unwrap_or(0);
            let cap = payload.get("char_cap").and_then(strict_int).unwrap_or(0);
            let sp = payload.get("source_path").and_then(Value::as_str);
            Ok(media_format_projection_block(
                index,
                payload.get("ref").unwrap_or(&Value::Null),
                sref,
                payload.get("chunks").unwrap_or(&Value::Null),
                mode,
                inj,
                tot,
                cap,
                sp,
            ))
        }
        "media.mcp_image_plan" => {
            let mime = payload
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let sha = payload
                .get("content_sha256")
                .and_then(Value::as_str)
                .unwrap_or("");
            let uid = payload
                .get("owner_user_id")
                .and_then(strict_int)
                .unwrap_or(0);
            let st = payload
                .get("source_tool")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tcid = payload
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ord = payload.get("ordinal").and_then(strict_int).unwrap_or(0);
            media_mcp_image_plan(mime, sha, uid, st, tcid, ord)
        }

        // ---- Cluster F: api_response & api_v4 ----
        "api_resp.v4_problem_spec" => {
            let status = payload.get("status").and_then(strict_int).unwrap_or(400);
            let p500 = payload.get("public_500_detail").and_then(Value::as_str);
            Ok(api_resp_v4_problem_spec(
                payload.get("error").unwrap_or(&Value::Null),
                status,
                payload.get("extras").unwrap_or(&Value::Null),
                p500,
            ))
        }
        "api_v4.rewrite_path" => {
            let r = payload.get("rule").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(api_v4_rewrite_path(r)))
        }
        "api_v4.legacy_requires_upgrade" => {
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let am = payload
                .get("active_major")
                .and_then(strict_int)
                .unwrap_or(4);
            let apim = payload.get("api_major").and_then(strict_int).unwrap_or(4);
            let prefixes: Vec<String> = payload
                .get("legacy_prefixes")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Bool(api_v4_legacy_requires_upgrade(
                path, am, apim, &prefixes,
            )))
        }
        "api_v4.success_envelope" => {
            let rid = payload
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("unassigned");
            let ms = payload
                .get("server_time_ms")
                .and_then(strict_int)
                .unwrap_or(0);
            Ok(api_v4_success_envelope(
                payload.get("data").unwrap_or(&Value::Null),
                rid,
                ms,
            ))
        }

        // ---- Cluster F: utils, css, event_envelope, error_fingerprint, branch_meta, ui_nav ----
        "utils.bracket_match_fix" => {
            let s = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(utils_bracket_match_fix(s)))
        }
        "utils.repair_json" => {
            let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
            Ok(utils_repair_json(raw))
        }
        "utils.safe_float" => Ok(utils_safe_float(
            payload.get("value").unwrap_or(&Value::Null),
            payload.get("default").unwrap_or(&json!(0.0)),
        )),
        "css.minify" => {
            let src = payload.get("src").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(css_minify(src)))
        }
        "css.bundle_content" => {
            let src = payload.get("src").and_then(Value::as_str).unwrap_or("");
            Ok(css_bundle_content(src))
        }
        "ev_env.execution_event_time_ms" => {
            let fb = payload.get("fallback_ms").and_then(strict_int).unwrap_or(0);
            Ok(Value::from(ev_execution_event_time_ms(
                payload.get("payload").unwrap_or(&Value::Null),
                fb,
            )?))
        }
        "ev_env.stamp" => ev_stamp(payload.get("payload").unwrap_or(&Value::Null)),
        "ev_env.without" => Ok(ev_without(payload.get("payload").unwrap_or(&Value::Null))),
        "ev_env.version" => Ok(Value::from(ev_version(
            payload.get("payload").unwrap_or(&Value::Null),
        ))),
        "ev_env.is_ignorable" => Ok(Value::Bool(ev_is_ignorable(
            payload.get("payload").unwrap_or(&Value::Null),
        ))),
        "ev_env.check_readable" => Ok(Value::String(
            ev_check_readable(payload.get("payload").unwrap_or(&Value::Null))?.to_owned(),
        )),
        "ev_env.validate_stream" => Ok(Value::Array(ev_validate_stream(
            payload.get("payloads").unwrap_or(&Value::Null),
        )?)),
        "err_fp.fingerprint" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let et = payload
                .get("exc_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(error_fingerprint(text, et)))
        }
        "branch_meta.classify" => Ok(branch_classify_title(
            payload.get("title").unwrap_or(&Value::Null),
        )),
        "ui_nav.build_directory" => Ok(Value::String(ui_nav_build_directory(
            payload.get("doc").unwrap_or(&Value::Null),
        ))),

        // ---- Cluster F: human_gate, shutdown_marker, env_health, rich_resp, settings_panels, safe_fetch, paper, img, pptx ----
        "human_gate.require_request_id" => {
            let f = payload.get("field").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(hg_require_request_id(
                payload.get("value").unwrap_or(&Value::Null),
                f,
            )?))
        }
        "human_gate.require_declared_choice" => hg_require_declared_choice(
            payload.get("question_round").unwrap_or(&Value::Null),
            payload.get("response").unwrap_or(&Value::Null),
        ),
        "human_gate.answered_guidance_round" => {
            let r = payload
                .get("response")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cid = payload
                .get("command_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(hg_answered_guidance_round(
                payload.get("question").unwrap_or(&Value::Null),
                r,
                cid,
            ))
        }
        "human_gate.preserve_guidance_answers" => Ok(hg_preserve_guidance_answers(
            payload.get("previous").unwrap_or(&Value::Null),
            payload.get("candidate").unwrap_or(&Value::Null),
        )),
        "shutdown.classify_marker" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(shutdown_classify_marker(
                payload.get("marker").unwrap_or(&Value::Null),
                now,
            ))
        }
        "shutdown.mark_clean_doc" => {
            let reason = payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("signal");
            let pid = payload.get("pid").and_then(strict_int).unwrap_or(0);
            let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(shutdown_mark_clean_doc(
                payload.get("current").unwrap_or(&Value::Null),
                reason,
                pid,
                host,
                now,
            ))
        }
        "shutdown.mark_drained_doc" => {
            let reason = payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("signal");
            let pid = payload.get("pid").and_then(strict_int).unwrap_or(0);
            let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(shutdown_mark_drained_doc(
                payload.get("current").unwrap_or(&Value::Null),
                reason,
                pid,
                host,
                now,
            ))
        }
        "shutdown.append_boot" => {
            let stamp = payload.get("stamp").and_then(Value::as_f64).unwrap_or(0.0);
            let crashed = payload
                .get("crashed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let keep = opt_usize(payload, "keep", 50);
            Ok(shutdown_append_boot(
                payload.get("raw").unwrap_or(&Value::Null),
                stamp,
                crashed,
                keep,
            ))
        }
        "shutdown.is_restart_storm" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let win = payload
                .get("window_secs")
                .and_then(Value::as_f64)
                .unwrap_or(120.0);
            let thr = opt_usize(payload, "threshold", 5);
            Ok(Value::Bool(shutdown_is_restart_storm(
                payload.get("boots").unwrap_or(&Value::Null),
                now,
                win,
                thr,
            )))
        }
        "env_health.canonical_name" => {
            let n = payload.get("name").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(eh_canonical_name(n)))
        }
        "env_health.strip_ext_suffix" => {
            let f = payload
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(match eh_strip_ext_suffix(f) {
                Some(b) => Value::String(b),
                None => Value::Null,
            })
        }
        "env_health.analyze_dist_info" => {
            let entries: Vec<String> = payload
                .get("entries")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(eh_analyze_dist_info(&entries)))
        }
        "env_health.analyze_shadow_so" => {
            let cands: Vec<String> = payload
                .get("candidates")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let rec: Vec<String> = payload
                .get("recorded")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(eh_analyze_shadow_so(&cands, &rec)))
        }
        "env_health.correlate_issues" => Ok(Value::Array(eh_correlate_issues(
            payload.get("dupes").unwrap_or(&Value::Null),
            payload.get("shadows").unwrap_or(&Value::Null),
        ))),
        "rich_resp.validate_blocks" => {
            rich_resp_validate_blocks(payload.get("blocks").unwrap_or(&Value::Null))
        }
        "settings_panels.find_markers" => {
            let html = payload.get("html").and_then(Value::as_str).unwrap_or("");
            Ok(json!(sp_find_markers(html)))
        }
        "settings_panels.strip_tab" => {
            let html = payload.get("html").and_then(Value::as_str).unwrap_or("");
            let tab = payload.get("tab").and_then(Value::as_str).unwrap_or("");
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("nav");
            Ok(sp_strip_tab(html, tab, kind))
        }
        "safe_fetch.ip_is_public" => {
            let ip = payload.get("ip").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(safe_fetch_ip_is_public(ip)))
        }
        "paper.hash" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(paper_hash(text)))
        }
        "paper.safe_hash_dir" => Ok(
            match paper_safe_hash_dir(payload.get("phash").unwrap_or(&Value::Null)) {
                Some(s) => Value::String(s),
                None => Value::Null,
            },
        ),
        "img.sniff_mime" => {
            let b64 = payload
                .get("head_b64")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(match image_sniff_mime(b64) {
                Some(m) => Value::String(m.to_owned()),
                None => Value::Null,
            })
        }
        "pptx.distribute_runs" => {
            let txt = payload
                .get("translated_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let lens: Vec<usize> = payload
                .get("orig_lengths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(strict_int)
                        .filter_map(|n| usize::try_from(n).ok())
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!(pptx_distribute_runs(txt, &lens)))
        }

        other => Err(CoreError::value(format!(
            "unknown tofu-core-lib op: {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version_ping_and_cluster_a_smoke() {
        let mut state = RpcState::new();
        let v = dispatch_op(&mut state, "version", &json!({})).unwrap();
        assert_eq!(v["crate"], "tofu-core-lib");
        let p = dispatch_op(&mut state, "ping", &json!({})).unwrap();
        assert_eq!(p["pong"], true);

        let plan = dispatch_op(
            &mut state,
            "plan.extract_proposed_plan",
            &json!({"text": "Intro\n<proposed_plan>\nStep 1\n</proposed_plan>"}),
        )
        .unwrap();
        assert_eq!(plan, "Step 1");

        let before = json!({"content": "hi", "rows": [1, 2, 3, 4]});
        let after = json!({"content": "hi there", "rows": [2, 3, 4, 5]});
        let patch = dispatch_op(
            &mut state,
            "projection.build_patch",
            &json!({"before": before, "after": after, "base_revision": 1, "target_revision": 2}),
        )
        .unwrap();
        let applied = dispatch_op(
            &mut state,
            "projection.apply_patch",
            &json!({"projection": before, "raw_patch": patch}),
        )
        .unwrap();
        assert_eq!(applied, after);
    }
}
