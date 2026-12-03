//! JSON-lines RPC state and operation dispatcher for `tofu-tools-cli`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::background_guidance::{
    background_command_guidance, background_wait_cap_advice, project_background_search_document,
    project_background_tool_guidance, project_leaf_worker_documents, project_leaf_worker_tools,
    project_no_saved_conversation_tools, project_pull_only_completion_documents,
    project_pull_only_completion_tools, project_run_completion_tools, result_controls,
};
use crate::code_api::{
    prepare_complete_code_api, prepare_discovery_code_api, render_ts_type, sha256_hex,
};
use crate::contracts::{
    adapt_legacy_search_document, build_search_document, check_argument_alternatives,
    clamp_arguments_to_schema, clamp_tool_arguments_from_documents, clone_decoded_result_schema,
    contract_tables,
    compile_execution_contract_documents, declared_wait_seconds, decoded_result_description,
    display_text_warning, display_text_warnings, effect_recovery_policy,
    encode_decoded_result_schema, json_type_name, matches_type, provider_tool_definitions,
    shorten_display_text, tool_schema_name, validate_and_resolve_contract,
    validate_contract_arguments, validate_schema_value, validate_tool_arguments_from_documents,
    wait_execution_timeout_ms,
};
use crate::discovery::{
    argument_signature, capability_search_concepts, disclosed_names_for_catalog, extract_terms,
    normalized_entries,
    record_search_items, route_capability_aliases, routed_native_spec_keys, schema_fingerprint,
    StickyExposureCache,
};
use crate::effect_interruption::interrupted_file_effect_changes;
use crate::error::{ToolsError, ToolsResult};
use crate::gateway_schema::{
    catalog_index, execute_program_schema, execute_schema, execute_tools_schema,
    gateway_tool_schemas, moonshot_schema_shape_error, normalize_provider_schema_anyof_types,
    normalize_provider_tool_schema, prepare_budget_preflight, preserve_background_wire_tools,
    project_decoded_result_schema, project_moonshot_root_object, required_property_error,
    resolve_tool_search_backend, sanitize_wire_tools, search_tools_schema,
    source_wire_tool_schema_error, tool_schema_fingerprint, wire_tool_schema_error,
    without_json_schema_annotations, without_schema_annotations, EXECUTE_NAME,
};
use crate::javascript_cache::{
    load as javascript_cache_load, store as javascript_cache_store,
};
use crate::hope_queue::{
    applicable_entries as hope_queue_applicable_entries, default_entries as hope_queue_default_entries,
    queues_in_conf as hope_queue_queues_in_conf, refusal as hope_queue_refusal,
    validate_document as hope_queue_validate_document,
};
use crate::gateway_search::{
    cursor_decode, cursor_encode, finalize_gateway_call, normalize_schema_value,
    normalize_unified_execute_payload, resolve_catalog_name_detail, search_executable_catalog,
    search_execution_notice, SearchRequest,
};
use crate::json_exact::{dump_python_json, parse_exact_json};
use crate::mcp_and_direct::{
    declared_direct_names, is_mcp_tool_name, live_direct_names, preserve_direct_wire_tools,
    withholds_mcp_tools, without_mcp_names, without_mcp_tools,
};
use crate::meta::{build_project_tool_meta, classify_not_run_badge};
use crate::moonshot_schema::{mfjs_schema_error, project_mfjs_schema};
use crate::process_and_restart::{
    aggregate_segment_classes, classify_segment_decision, filter_inherited_child_environment,
    invokes_package_installer, is_sensitive_inherited_env, is_test_run, merge_tool_path,
    parse_plugin_spec, path_inside_root, posix_normpath, require_handoff_id,
    resolve_enabled_plugins, resolve_posix_path, validate_custom_tool_spec,
    validate_custom_tool_specs, validate_environment,
};
use crate::programmatic::{
    budget_begin as programmatic_budget_begin, budget_commit as programmatic_budget_commit,
    budget_new as programmatic_budget_new, called_tool, catalog_search_arguments,
    encode_programmatic_output,
    local_programmatic_tool_names, local_ptc_guidance, observation_payload,
    parse_user_action_requirement, program_backend, programmatic_output_schema, programmatic_tier,
    requirement_scope, split_batch_limits, text_lane_content, truncate_utf8,
};
use crate::result_envelope::{
    evidence_projection, legacy_evidence_id, model_projection, sparse_result_items,
    split_trusted_envelope, tool_error_next_action, tool_result_error_from_value,
    tool_result_observation, validate_program_input_dict, with_program_input_text,
};
use crate::result_projections::{
    compact_text_field_exact, compact_text_field_value, file_read_result_projection_item,
    gateway_result_children_json, is_file_read_projection, load_text_field,
    normalize_file_read_projection_items, project_artifact_result, project_gateway_result,
    text_section,
};
use crate::result_surfaces::{
    audit_model_result, inspect_result_document, inspect_swarm_notification, inspect_tool_round,
    project_model_source, requires_canonical_budget, result_policy,
};
use crate::todo::{
    apply_todo_operation, board_todo_state, compact_todo_rounds_for_replay, incomplete_todos,
    normalise_state, normalize_todos, render_todo_list, render_todo_snapshot, result_text,
    todo_list_command_name,
};
use crate::deep_tools_part2::{
    decoded_artifact_result_schema, env_caps_missing, env_caps_public_section,
    env_caps_search_availability, env_caps_section_schema, env_caps_unavailable_tool,
    gateway_budget_preflight, gateway_plan_local_wire, gateway_plan_ptc_wire,
    gateway_prepare_execute_request, gateway_sanitize_wire_batch, program_results_binding,
    program_results_snapshot_json_type, program_results_unavailable,
    program_results_validate_query, program_results_validate_selector, result_value_capture_mcp,
    result_value_text_chunks, rich_response_build_tools, tool_result_artifact_contracts_data,
};
use crate::registry_core::{
    build_tool_inventory_rows, builtin_specs_catalog, bundled_discovery_aliases,
    bundled_plugin_search_availability, declared_effect_recovery, optional_specs_catalog,
    plan_spec_contribution, validate_spec_selection, validate_tool_spec_registration,
};
use crate::tool_catalog::{
    browser_catalog, browser_site_tool, coordinator_catalog, poll_coordinator_tool,
    produce_catalog, project_catalog, project_retired_edit_operation_error,
    project_run_command_directory_error, search_render_vertical_section, search_tool_schema,
    static_module_catalog,
};
use crate::tool_lifecycle::{
    build_tool_wire_baseline, compute_tool_catalog_delta, disabled_tool_search_availability,
    is_tool_disabled, matching_disabled_rule, normalize_disabled_tools, reconcile_tool_lifecycle,
    validate_tool_wire_baseline,
};
use crate::wire_schema::canonicalize_tool_definition;

#[derive(Default)]
pub struct RpcState {
    pub sticky_exposure: StickyExposureCache,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

fn str_arg<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_str_arg<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn strict_opt_str_arg<'a>(
    payload: &'a Value,
    key: &str,
    err_msg: &str,
) -> ToolsResult<Option<&'a str>> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(ToolsError::value_error(err_msg)),
    }
}

fn bool_arg(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn i64_arg(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_i64_arg(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

fn vec_arg(payload: &Value, key: &str) -> Vec<Value> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn string_set_arg(payload: &Value, key: &str) -> HashSet<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn string_vec_arg(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn empty_map() -> Map<String, Value> {
    Map::new()
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> ToolsResult<Value> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-tools",
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "pure-rust",
            "libpython": false,
        })),

        // ── wire_schema ──────────────────────────────────────────────────
        "canonicalize_tool_definition" | "canonicalize" => {
            let tool = payload.get("tool").unwrap_or(payload);
            let (out, changed) = canonicalize_tool_definition(tool);
            Ok(json!({"tool": out, "changed": changed}))
        }

        // ── moonshot_schema ──────────────────────────────────────────────
        "project_mfjs_schema" | "mfjs" => {
            let schema = payload.get("schema").unwrap_or(&Value::Null);
            let path = opt_str_arg(payload, "path").unwrap_or("$");
            let proj = project_mfjs_schema(schema, path);
            Ok(json!({
                "schema": proj.schema,
                "repairs": proj.repairs,
                "error": proj.error,
                "unchanged": proj.unchanged,
            }))
        }
        "mfjs_schema_error" => {
            let schema = payload.get("schema").unwrap_or(&Value::Null);
            let path = opt_str_arg(payload, "path").unwrap_or("$");
            let root = bool_arg(payload, "root", true);
            Ok(Value::String(mfjs_schema_error(schema, path, root)))
        }

        // ── contracts & deadlines & effect_recovery ──────────────────────
        "provider_tool_definitions" => {
            let tools = vec_arg(payload, "tools");
            let (out, changed) = provider_tool_definitions(&tools);
            Ok(json!({"tools": out, "changed": changed}))
        }
        "encode_decoded_result_schema" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(encode_decoded_result_schema(value)?))
        }
        "clone_decoded_result_schema" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            clone_decoded_result_schema(value)
        }
        "decoded_result_description" => Ok(Value::String(decoded_result_description(
            str_arg(payload, "description"),
            str_arg(payload, "serialized_schema"),
        ))),
        "tool_schema_name" => Ok(Value::String(tool_schema_name(
            payload.get("tool").unwrap_or(&Value::Null),
        ))),
        "json_type_name" => Ok(Value::String(
            json_type_name(payload.get("value").unwrap_or(&Value::Null)).into(),
        )),
        "matches_type" => Ok(Value::Bool(matches_type(
            payload.get("value").unwrap_or(&Value::Null),
            str_arg(payload, "expected"),
        ))),
        "validate_schema_value" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let schema = payload
                .get("schema")
                .and_then(Value::as_object)
                .ok_or_else(|| ToolsError::value_error("schema must be an object"))?;
            let path = opt_str_arg(payload, "path").unwrap_or("$");
            let content_paths = string_set_arg(payload, "content_paths");
            let allowed_extras = string_set_arg(payload, "allowed_extras");
            validate_schema_value(value, schema, path, &content_paths, &allowed_extras)
        }
        "validate_contract_arguments" => {
            let tool_name = str_arg(payload, "tool_name");
            let params = payload
                .get("parameters")
                .and_then(Value::as_object)
                .ok_or_else(|| ToolsError::value_error("parameters must be an object"))?;
            let value = payload.get("value").unwrap_or(&Value::Null);
            validate_contract_arguments(tool_name, params, value)
        }
        "validate_tool_arguments_from_documents" | "validate" => {
            let docs = payload.get("documents_by_name").and_then(Value::as_object);
            let tool_name = str_arg(payload, "tool_name");
            let value = payload.get("value").unwrap_or(&Value::Null);
            validate_tool_arguments_from_documents(docs, tool_name, value)
        }
        "contract_tables" => Ok(contract_tables()),
        "check_argument_alternatives" => {
            let tool_name = str_arg(payload, "tool_name");
            let value = payload.get("value").unwrap_or(&Value::Null);
            check_argument_alternatives(tool_name, value)?;
            Ok(Value::Bool(true))
        }
        "validate_and_resolve_contract" => {
            let shell_arg = strict_opt_str_arg(
                payload,
                "shell_command_argument",
                "shell_command_argument must name a string parameter",
            )?;
            let eff_rec =
                strict_opt_str_arg(payload, "effect_recovery", "invalid effect recovery policy")?;
            let (policy, decoded) = validate_and_resolve_contract(
                str_arg(payload, "name"),
                payload.get("parameters").unwrap_or(&Value::Null),
                opt_str_arg(payload, "permission").unwrap_or("read"),
                opt_str_arg(payload, "idempotency").unwrap_or("read_only"),
                bool_arg(payload, "ptc_eligible", false),
                opt_str_arg(payload, "result_recovery").unwrap_or("artifact"),
                payload.get("decoded_result_schema"),
                shell_arg,
                eff_rec,
            )?;
            Ok(json!({
                "effect_recovery": policy,
                "decoded_result_schema": decoded,
            }))
        }
        "build_search_document" => {
            let search_metadata = string_vec_arg(payload, "search_metadata");
            let errors = vec_arg(payload, "errors");
            let shell_arg = strict_opt_str_arg(
                payload,
                "shell_command_argument",
                "shell_command_argument must name a string parameter",
            )?;
            let eff_rec =
                strict_opt_str_arg(payload, "effect_recovery", "invalid effect recovery policy")?;
            build_search_document(
                str_arg(payload, "name"),
                payload.get("parameters").unwrap_or(&Value::Null),
                str_arg(payload, "model_description"),
                &search_metadata,
                str_arg(payload, "detailed_help"),
                opt_str_arg(payload, "permission").unwrap_or("read"),
                opt_str_arg(payload, "idempotency").unwrap_or("read_only"),
                &errors,
                bool_arg(payload, "ptc_eligible", false),
                opt_str_arg(payload, "namespace").unwrap_or("general"),
                opt_str_arg(payload, "result_recovery").unwrap_or("artifact"),
                payload.get("decoded_result_schema"),
                shell_arg,
                eff_rec,
            )
        }
        "adapt_legacy_search_document" => {
            let search_metadata = string_vec_arg(payload, "search_metadata");
            let shell_arg = strict_opt_str_arg(
                payload,
                "shell_command_argument",
                "shell_command_argument must name a string parameter",
            )?;
            let eff_rec =
                strict_opt_str_arg(payload, "effect_recovery", "invalid effect recovery policy")?;
            adapt_legacy_search_document(
                payload.get("schema").unwrap_or(&Value::Null),
                opt_str_arg(payload, "namespace").unwrap_or("general"),
                &search_metadata,
                opt_str_arg(payload, "permission").unwrap_or("read"),
                opt_str_arg(payload, "idempotency").unwrap_or("read_only"),
                bool_arg(payload, "ptc_eligible", false),
                opt_str_arg(payload, "result_recovery").unwrap_or("artifact"),
                shell_arg,
                eff_rec,
            )
        }
        "compile_execution_contract_documents" => {
            let schemas = vec_arg(payload, "schemas");
            let auth = payload
                .get("authoritative_documents_by_name")
                .and_then(Value::as_object);
            let ns = opt_str_arg(payload, "namespace").unwrap_or("general");
            let docs = compile_execution_contract_documents(&schemas, auth, ns)?;
            Ok(Value::Object(docs))
        }
        "clamp_arguments_to_schema" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let schema = payload.get("schema").unwrap_or(&Value::Null);
            let trunc = string_set_arg(payload, "truncatable");
            let exempt = string_set_arg(payload, "clamp_exempt");
            let (out, repairs, changed) = clamp_arguments_to_schema(value, schema, &trunc, &exempt);
            let repair_pairs: Vec<Value> =
                repairs.into_iter().map(|(p, k)| json!([p, k])).collect();
            Ok(json!({"value": out, "repairs": repair_pairs, "changed": changed}))
        }
        "clamp_tool_arguments_from_documents" => {
            let docs = payload.get("documents_by_name").and_then(Value::as_object);
            let tool_name = str_arg(payload, "tool_name");
            let value = payload.get("value").unwrap_or(&Value::Null);
            let (out, repairs, changed) =
                clamp_tool_arguments_from_documents(docs, tool_name, value);
            let repair_pairs: Vec<Value> =
                repairs.into_iter().map(|(p, k)| json!([p, k])).collect();
            Ok(json!({"value": out, "repairs": repair_pairs, "changed": changed}))
        }
        "shorten_display_text" => Ok(Value::String(shorten_display_text(
            str_arg(payload, "value"),
            i64_arg(payload, "limit", 0),
        ))),
        "display_text_warning" => Ok(Value::String(display_text_warning(
            str_arg(payload, "path"),
            opt_str_arg(payload, "before"),
            opt_str_arg(payload, "after"),
        ))),
        "display_text_warnings" => {
            let repairs: Vec<(String, String)> = vec_arg(payload, "repairs")
                .into_iter()
                .filter_map(|v| {
                    let arr = v.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_string(),
                        arr.get(1)?.as_str()?.to_string(),
                    ))
                })
                .collect();
            let notes = display_text_warnings(
                payload.get("original").unwrap_or(&Value::Null),
                payload.get("repaired").unwrap_or(&Value::Null),
                &repairs,
            );
            Ok(json!(notes))
        }
        "effect_recovery_policy" => Ok(Value::String(
            effect_recovery_policy(
                payload.get("documents").unwrap_or(&Value::Null),
                str_arg(payload, "tool_name"),
            )
            .into(),
        )),
        "declared_wait_seconds" => {
            let tool_schema = payload.get("tool_schema").unwrap_or(&Value::Null);
            let args = payload.get("arguments").and_then(Value::as_object);
            match declared_wait_seconds(tool_schema, args)? {
                Some(v) => Ok(json!(v)),
                None => Ok(Value::Null),
            }
        }
        "wait_execution_timeout_ms" => {
            let tool_schema = payload.get("tool_schema").unwrap_or(&Value::Null);
            let args = payload.get("arguments").and_then(Value::as_object);
            match wait_execution_timeout_ms(tool_schema, args)? {
                Some(v) => Ok(json!(v)),
                None => Ok(Value::Null),
            }
        }

        // ── mcp_exposure & direct_wire ───────────────────────────────────
        "is_mcp_tool_name" => Ok(Value::Bool(is_mcp_tool_name(
            payload.get("name").unwrap_or(&Value::Null),
        ))),
        "without_mcp_tools" => Ok(Value::Array(without_mcp_tools(&vec_arg(payload, "tools")))),
        "without_mcp_names" => Ok(Value::Array(without_mcp_names(&vec_arg(payload, "names")))),
        "withholds_mcp_tools" => Ok(Value::Bool(withholds_mcp_tools(
            &vec_arg(payload, "authority"),
            &vec_arg(payload, "visible"),
        ))),
        "declared_direct_names" => {
            let mut names: Vec<String> =
                declared_direct_names(payload.get("declared").unwrap_or(&Value::Null))
                    .into_iter()
                    .collect();
            names.sort();
            Ok(json!(names))
        }
        "live_direct_names" => {
            let mut names: Vec<String> = live_direct_names(
                &vec_arg(payload, "authority_catalog"),
                payload.get("declared").unwrap_or(&Value::Null),
            )
            .into_iter()
            .collect();
            names.sort();
            Ok(json!(names))
        }
        "preserve_direct_wire_tools" => Ok(Value::Array(preserve_direct_wire_tools(
            &vec_arg(payload, "tools"),
            &vec_arg(payload, "authority_catalog"),
            payload.get("declared").unwrap_or(&Value::Null),
        ))),

        // ── discovery, routing & disclosure_state ────────────────────────
        "capability_search_concepts" => Ok(capability_search_concepts()),
        "route_capability_aliases" => {
            Ok(json!(route_capability_aliases(str_arg(payload, "group"))))
        }
        "extract_terms" => Ok(json!(extract_terms(
            &str_arg(payload, "text").to_lowercase()
        ))),
        "routed_native_spec_keys" => {
            let ctx = payload
                .get("ctx")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let specs = vec_arg(payload, "specs");
            Ok(json!(routed_native_spec_keys(
                &ctx,
                &specs,
                &mut state.sticky_exposure
            )))
        }
        "reset_sticky_exposure" => {
            state.sticky_exposure.clear();
            Ok(Value::Bool(true))
        }
        "schema_fingerprint" => Ok(Value::String(schema_fingerprint(
            payload.get("schema").unwrap_or(&Value::Null),
        ))),
        "argument_signature" => Ok(Value::Object(argument_signature(
            payload.get("schema").unwrap_or(&Value::Null),
        ))),
        "disclosed_entries" => Ok(Value::Array(
            normalized_entries(payload.get("state").unwrap_or(&Value::Null))
                .into_iter()
                .map(Value::Object)
                .collect(),
        )),
        "disclosed_names_for_catalog" => Ok(json!(disclosed_names_for_catalog(
            payload.get("state").unwrap_or(&Value::Null),
            &vec_arg(payload, "catalog"),
        ))),
        "record_search_items" => Ok(record_search_items(
            payload.get("state").unwrap_or(&Value::Null),
            &vec_arg(payload, "items"),
            &vec_arg(payload, "catalog"),
        )),

        // ── background_guidance ──────────────────────────────────────────
        "result_controls" => {
            let mut controls: Vec<String> = result_controls(&vec_arg(payload, "catalog"))
                .into_iter()
                .collect();
            controls.sort();
            Ok(json!(controls))
        }
        "background_command_guidance" => Ok(Value::String(background_command_guidance(
            &vec_arg(payload, "authority_catalog"),
            opt_str_arg(payload, "delivery").unwrap_or("conversation"),
            bool_arg(payload, "outlives_run", false),
            bool_arg(payload, "ends_with_response", false),
        ))),
        "background_wait_cap_advice" => Ok(Value::String(background_wait_cap_advice(
            str_arg(payload, "command_id"),
            opt_str_arg(payload, "delivery").unwrap_or("conversation"),
        ))),
        "project_leaf_worker_tools" => Ok(Value::Array(project_leaf_worker_tools(&vec_arg(
            payload, "tools",
        )))),
        "project_leaf_worker_documents" => Ok(project_leaf_worker_documents(
            payload.get("documents_by_name").unwrap_or(&Value::Null),
        )),
        "project_no_saved_conversation_tools" => Ok(Value::Array(
            project_no_saved_conversation_tools(&vec_arg(payload, "tools")),
        )),
        "project_run_completion_tools" => Ok(Value::Array(project_run_completion_tools(&vec_arg(
            payload, "tools",
        )))),
        "project_pull_only_completion_tools" => Ok(Value::Array(
            project_pull_only_completion_tools(&vec_arg(payload, "tools")),
        )),
        "project_pull_only_completion_documents" => Ok(project_pull_only_completion_documents(
            payload.get("documents_by_name").unwrap_or(&Value::Null),
        )),
        "project_background_tool_guidance" => Ok(Value::Array(project_background_tool_guidance(
            &vec_arg(payload, "tools"),
            &vec_arg(payload, "authority_catalog"),
        ))),
        "project_background_search_document" => Ok(project_background_search_document(
            payload.get("document").unwrap_or(&Value::Null),
            &vec_arg(payload, "authority_catalog"),
        )),

        // ── code_api ─────────────────────────────────────────────────────
        "code_api_type" => Ok(Value::String(render_ts_type(
            payload.get("schema").unwrap_or(&Value::Null),
            i64_arg(payload, "depth", 0).max(0) as usize,
        ))),
        "prepare_complete_code_api" => Ok(prepare_complete_code_api(
            &vec_arg(payload, "catalog"),
            &string_set_arg(payload, "excluded_names"),
        )),
        "prepare_discovery_code_api" => Ok(prepare_discovery_code_api(
            &vec_arg(payload, "catalog"),
            &string_set_arg(payload, "excluded_names"),
            i64_arg(payload, "discovery_result_chars", 24000).max(0) as usize,
        )),
        "sha256_hex" => Ok(Value::String(sha256_hex(str_arg(payload, "text")))),

        // ── gateway_schema & gateway_search ──────────────────────────────
        "search_tools_schema" => Ok(search_tools_schema()),
        "execute_tools_schema" => Ok(execute_tools_schema(bool_arg(
            payload,
            "include_program",
            true,
        ))),
        "execute_program_schema" => Ok(execute_program_schema()),
        "execute_schema" => Ok(execute_schema(bool_arg(payload, "include_program", true))),
        "gateway_tool_schemas" => Ok(Value::Array(gateway_tool_schemas(
            bool_arg(payload, "include_search", true),
            payload.get("include_execute").and_then(Value::as_bool),
            bool_arg(payload, "include_program_action", false),
        ))),
        "tool_schema_fingerprint" => Ok(Value::String(tool_schema_fingerprint(&vec_arg(
            payload, "tools",
        )))),
        "catalog_index" => Ok(Value::Object(catalog_index(&vec_arg(payload, "catalog")))),
        "resolve_tool_search_backend" => Ok(Value::String(
            resolve_tool_search_backend(str_arg(payload, "mode")).into(),
        )),
        "preserve_background_wire_tools" => Ok(Value::Array(preserve_background_wire_tools(
            &vec_arg(payload, "tools"),
            &vec_arg(payload, "authority_catalog"),
        ))),
        "project_moonshot_root_object" => {
            let schema = payload
                .get("schema")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let path = opt_str_arg(payload, "path").unwrap_or("$");
            let (out, repairs, error, unchanged) = project_moonshot_root_object(&schema, path);
            Ok(json!({
                "schema": out,
                "repairs": repairs,
                "error": error,
                "unchanged": unchanged,
            }))
        }
        "normalize_provider_schema_anyof_types" => {
            let schema = payload
                .get("schema")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let path = opt_str_arg(payload, "path").unwrap_or("$");
            let (out, repairs, error, unchanged) =
                normalize_provider_schema_anyof_types(&schema, path);
            Ok(json!({
                "schema": out,
                "repairs": repairs,
                "error": error,
                "unchanged": unchanged,
            }))
        }
        "normalize_provider_tool_schema" => {
            let tool = payload.get("tool").unwrap_or(&Value::Null);
            let kimi = bool_arg(payload, "kimi", false);
            let (out, repairs, error, unchanged) = normalize_provider_tool_schema(tool, kimi);
            Ok(json!({
                "tool": out,
                "repairs": repairs,
                "error": error,
                "unchanged": unchanged,
            }))
        }
        "without_json_schema_annotations" => {
            let schema = payload
                .get("schema")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(without_json_schema_annotations(&schema))
        }
        "without_schema_annotations" => Ok(without_schema_annotations(
            payload.get("value").unwrap_or(&Value::Null),
        )),
        "required_property_error" => {
            let schema = payload
                .get("schema")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let path = opt_str_arg(payload, "path").unwrap_or("$");
            let inherited = string_set_arg(payload, "inherited_properties");
            Ok(Value::String(required_property_error(
                &schema, path, &inherited,
            )))
        }
        "moonshot_schema_shape_error" => {
            let schema = payload
                .get("schema")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let path = opt_str_arg(payload, "path").unwrap_or("$");
            let root = bool_arg(payload, "root", false);
            Ok(Value::String(moonshot_schema_shape_error(
                &schema, path, root,
            )))
        }
        "wire_tool_schema_error" => Ok(Value::String(wire_tool_schema_error(
            payload.get("tool").unwrap_or(&Value::Null),
            bool_arg(payload, "kimi", false),
        ))),
        "source_wire_tool_schema_error" => Ok(Value::String(source_wire_tool_schema_error(
            payload.get("tool").unwrap_or(&Value::Null),
            bool_arg(payload, "kimi", false),
        ))),
        "project_decoded_result_schema" => Ok(project_decoded_result_schema(
            payload.get("tool").unwrap_or(&Value::Null),
        )),
        "sanitize_wire_tools" | "sanitize" => Ok(sanitize_wire_tools(
            &vec_arg(payload, "tools"),
            bool_arg(payload, "kimi", false),
        )),
        "prepare_budget_preflight" => Ok(prepare_budget_preflight(
            &vec_arg(payload, "tools"),
            bool_arg(payload, "kimi", false),
            &string_set_arg(payload, "priority_names"),
            &string_set_arg(payload, "required_names"),
        )),
        "cursor_encode" => Ok(Value::String(cursor_encode(
            i64_arg(payload, "offset", 0).max(0) as usize,
        ))),
        "cursor_decode" => match cursor_decode(str_arg(payload, "cursor")) {
            Ok(n) => Ok(json!(n)),
            Err(code) => Err(ToolsError::value_error(code)),
        },
        "search_execution_notice" => Ok(Value::String(
            search_execution_notice(
                opt_str_arg(payload, "execution_gateway").unwrap_or(EXECUTE_NAME),
            )
            .into(),
        )),
        "search_executable_catalog" | "search" => {
            let catalog = vec_arg(payload, "catalog");
            let ns_map = payload
                .get("namespace_by_name")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(empty_map);
            let st_map = payload
                .get("search_text_by_name")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(empty_map);
            let cd_map = payload
                .get("contract_documents_by_name")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(empty_map);
            let visible = string_set_arg(payload, "visible_names");
            let disclosed = string_set_arg(payload, "disclosed_names");
            let pre_alias = payload
                .get("pre_resolved_alias")
                .and_then(Value::as_array)
                .and_then(|arr| Some((arr.first()?.as_str()?, arr.get(1)?.as_str()?)));
            let req = SearchRequest {
                catalog: &catalog,
                query: str_arg(payload, "query"),
                namespace: str_arg(payload, "namespace"),
                limit: opt_i64_arg(payload, "limit"),
                cursor: str_arg(payload, "cursor"),
                namespace_by_name: &ns_map,
                search_text_by_name: &st_map,
                contract_documents_by_name: &cd_map,
                visible_names: &visible,
                disclosed_names: &disclosed,
                execution_gateway: opt_str_arg(payload, "execution_gateway")
                    .unwrap_or(EXECUTE_NAME),
                pre_resolved_alias: pre_alias,
            };
            Ok(search_executable_catalog(&req))
        }
        "resolve_catalog_name_detail" => {
            let catalog = vec_arg(payload, "catalog");
            let ns_map = payload
                .get("namespace_by_name")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(empty_map);
            let unavail = payload.get("unavailable").and_then(Value::as_object);
            let curated = payload
                .get("curated_alias")
                .and_then(Value::as_array)
                .and_then(|arr| Some((arr.first()?.as_str()?, arr.get(1)?.as_str()?)));
            let fuzzy: Vec<(String, f64)> = vec_arg(payload, "fuzzy_scores")
                .into_iter()
                .filter_map(|v| {
                    let arr = v.as_array()?;
                    Some((arr.first()?.as_str()?.to_string(), arr.get(1)?.as_f64()?))
                })
                .collect();
            let (name, err, repair) = resolve_catalog_name_detail(
                str_arg(payload, "raw_name"),
                &catalog,
                &ns_map,
                unavail,
                curated,
                &fuzzy,
            );
            Ok(json!({
                "name": name,
                "error": err,
                "repair": repair,
            }))
        }
        "normalize_schema_value" => {
            let mut repairs = vec_arg(payload, "repairs");
            let src_args = payload.get("source_arguments").and_then(Value::as_object);
            match normalize_schema_value(
                payload.get("value").unwrap_or(&Value::Null),
                payload.get("schema").unwrap_or(&Value::Null),
                opt_str_arg(payload, "path").unwrap_or("$.arguments"),
                &mut repairs,
                src_args,
            ) {
                Ok(val) => Ok(json!({"ok": true, "value": val, "repairs": repairs})),
                Err(detail) => Ok(json!({"ok": false, "error": detail, "repairs": repairs})),
            }
        }
        "normalize_unified_execute_payload" => {
            normalize_unified_execute_payload(payload.get("payload").unwrap_or(&Value::Null))
        }
        "finalize_gateway_call" => {
            let catalog = vec_arg(payload, "catalog");
            let docs = payload
                .get("contract_documents_by_name")
                .and_then(Value::as_object);
            let init_repairs = vec_arg(payload, "initial_repairs");
            let (call, err) = finalize_gateway_call(
                str_arg(payload, "name"),
                payload.get("raw_args").unwrap_or(&Value::Null),
                payload.get("decoded_args").unwrap_or(&Value::Null),
                &init_repairs,
                &catalog,
                docs,
                str_arg(payload, "gateway_call_id"),
                i64_arg(payload, "index", 0).max(0) as usize,
                opt_str_arg(payload, "source").unwrap_or("execute_calls"),
                opt_str_arg(payload, "supplied_id"),
            );
            Ok(json!({"call": call, "error": err}))
        }

        "javascript_cache_load" => Ok(javascript_cache_load(
            str_arg(payload, "path"),
            opt_i64_arg(payload, "owner_uid").map(|uid| uid.max(0) as u64),
        )),
        "javascript_cache_store" => javascript_cache_store(
            str_arg(payload, "path"),
            str_arg(payload, "payload_b64"),
        ),

        "interrupted_file_effect_changes" => Ok(Value::Array(
            interrupted_file_effect_changes(
                payload.get("projection").unwrap_or(&Value::Null),
                str_arg(payload, "conversation_id"),
                str_arg(payload, "turn_id"),
                str_arg(payload, "attempt_id"),
                str_arg(payload, "task_id"),
            ),
        )),

        "hope_queue_default_entries" => Ok(hope_queue_default_entries()),
        "hope_queue_validate_document" => Ok(Value::Array(hope_queue_validate_document(
            payload.get("document").unwrap_or(&Value::Null),
        )?)),
        "hope_queue_queues_in_conf" => Ok(Value::Array(
            hope_queue_queues_in_conf(payload.get("text").unwrap_or(&Value::Null))
                .into_iter()
                .map(Value::String)
                .collect(),
        )),
        "hope_queue_applicable_entries" => Ok(Value::Array(hope_queue_applicable_entries(
            &vec_arg(payload, "entries"),
            opt_str_arg(payload, "project"),
            opt_str_arg(payload, "canonical_project"),
            &vec_arg(payload, "canonical_projects"),
        ))),
        "hope_queue_refusal" => Ok(hope_queue_refusal(
            &vec_arg(payload, "applicable"),
            &vec_arg(payload, "queues"),
            bool_arg(payload, "conf_unknown", false),
            str_arg(payload, "policy_path"),
            str_arg(payload, "policy_source"),
            str_arg(payload, "policy_described"),
        )),

        // ── result_projections ───────────────────────────────────────────
        "text_section" => Ok(Value::String(text_section(
            str_arg(payload, "field"),
            str_arg(payload, "body"),
        ))),
        "compact_text_field" => {
            let field = str_arg(payload, "field");
            let orig = opt_str_arg(payload, "original");
            if let Some(exact_json_str) = opt_str_arg(payload, "value_json") {
                if let Ok(parsed) = parse_exact_json(exact_json_str) {
                    if let Some(entries) = parsed.as_object() {
                        return Ok(Value::String(compact_text_field_exact(
                            entries, field, orig,
                        )));
                    }
                }
                return Ok(Value::String(orig.unwrap_or(exact_json_str).to_string()));
            }
            let map = payload
                .get("value")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(compact_text_field_value(
                &map,
                field,
                orig,
                bool_arg(payload, "sort_keys", false),
            )))
        }
        "load_text_field" => {
            match load_text_field(str_arg(payload, "text"), str_arg(payload, "field")) {
                Some(v) => Ok(v),
                None => Ok(Value::Null),
            }
        }
        "file_read_result_projection_item" => Ok(file_read_result_projection_item(
            i64_arg(payload, "index", 1),
            str_arg(payload, "path"),
            payload.get("result").unwrap_or(&Value::Null),
            payload.get("start_line"),
            payload.get("end_line"),
            opt_str_arg(payload, "status"),
        )),
        "normalize_file_read_projection_items" => {
            let raw_items = payload.get("raw_items").and_then(Value::as_array);
            let tool_args = payload.get("tool_arguments").and_then(Value::as_object);
            Ok(Value::Array(normalize_file_read_projection_items(
                raw_items.map(Vec::as_slice),
                tool_args,
            )))
        }
        "is_file_read_projection" => Ok(Value::Bool(is_file_read_projection(&vec_arg(
            payload, "items",
        )))),
        "project_artifact_result" => {
            match project_artifact_result(str_arg(payload, "tool_name"), str_arg(payload, "text")) {
                Some(s) => Ok(Value::String(s)),
                None => Ok(Value::Null),
            }
        }
        "project_gateway_result" => {
            match project_gateway_result(str_arg(payload, "tool_name"), str_arg(payload, "text")) {
                Some(s) => Ok(Value::String(s)),
                None => Ok(Value::Null),
            }
        }
        "gateway_result_children_json" => {
            match gateway_result_children_json(str_arg(payload, "text")) {
                Some(s) => Ok(Value::String(s)),
                None => Ok(Value::Null),
            }
        }

        // ── result_envelope ──────────────────────────────────────────────
        "model_projection" => {
            let map = payload
                .get("value")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let (text, kind) = model_projection(&map);
            Ok(json!({"model_text": text, "projection_kind": kind}))
        }
        "evidence_projection" => {
            let map = payload
                .get("value")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Object(evidence_projection(
                &map,
                str_arg(payload, "model_text"),
                str_arg(payload, "envelope_text"),
                str_arg(payload, "projection_kind"),
            )))
        }
        "split_trusted_envelope" => {
            let (model_text, evidence) = split_trusted_envelope(str_arg(payload, "envelope_text"));
            Ok(json!({
                "model_text": model_text,
                "evidence": evidence.map(Value::Object),
            }))
        }
        "with_program_input_text" => {
            let out = with_program_input_text(
                str_arg(payload, "envelope_text"),
                payload.get("program_input"),
            );
            Ok(out.map(Value::String).unwrap_or(Value::Null))
        }
        "validate_program_input_dict" => {
            let out = validate_program_input_dict(payload.get("value").unwrap_or(&Value::Null));
            Ok(out.map(Value::Object).unwrap_or(Value::Null))
        }
        "sparse_result_items" => {
            let out = sparse_result_items(payload.get("value").unwrap_or(&Value::Null));
            Ok(out.map(Value::Array).unwrap_or(Value::Null))
        }
        "tool_error_next_action" => Ok(Value::String(tool_error_next_action(opt_str_arg(
            payload, "value",
        )))),
        "tool_result_error" => {
            match tool_result_error_from_value(payload.get("value").unwrap_or(&Value::Null)) {
                Some(err) => Ok(json!({
                    "code": err.code,
                    "retryable": err.retryable,
                    "next_action": err.next_action,
                    "message": err.message,
                })),
                None => Ok(Value::Null),
            }
        }
        "tool_result_observation" => {
            let ev = payload.get("evidence").and_then(Value::as_object);
            match tool_result_observation(str_arg(payload, "content_text"), ev) {
                Some(obs) => Ok(obs),
                None => Ok(Value::Null),
            }
        }
        "legacy_evidence_id" => Ok(Value::String(legacy_evidence_id(str_arg(
            payload, "content",
        )))),
        "compact_json" => Ok(Value::String(dump_python_json(
            payload.get("value").unwrap_or(&Value::Null),
            bool_arg(payload, "ensure_ascii", false),
            bool_arg(payload, "sort_keys", true),
        ))),

        // ── result_surfaces ──────────────────────────────────────────────
        "result_policy" => Ok(result_policy(str_arg(payload, "tool_name"))),
        "requires_canonical_budget" => Ok(Value::Bool(requires_canonical_budget(str_arg(
            payload,
            "tool_name",
        )))),
        "project_model_source" | "project-result" => Ok(Value::String(project_model_source(
            str_arg(payload, "tool_name"),
            str_arg(payload, "source"),
        ))),
        "audit_model_result" | "audit" => Ok(audit_model_result(
            payload.get("content").unwrap_or(&Value::Null),
        )),
        "inspect_tool_round" => {
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(inspect_tool_round(
                &row,
                opt_i64_arg(payload, "preview_chars"),
            ))
        }
        "inspect_swarm_notification" => {
            let prev = payload
                .get("preview")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(inspect_swarm_notification(
                &prev,
                opt_i64_arg(payload, "preview_chars"),
            ))
        }
        "inspect_result_document" => {
            let doc = payload
                .get("document")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(inspect_result_document(
                &doc,
                opt_str_arg(payload, "tool_call_id"),
                opt_i64_arg(payload, "max_results"),
                opt_i64_arg(payload, "preview_chars"),
            ))
        }

        // ── meta ─────────────────────────────────────────────────────────
        "build_project_tool_meta" | "meta" => {
            let fn_args = payload
                .get("fn_args")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(build_project_tool_meta(
                str_arg(payload, "fn_name"),
                &fn_args,
                str_arg(payload, "tool_content"),
            ))
        }
        "classify_not_run_badge" => Ok(Value::String(
            classify_not_run_badge(str_arg(payload, "reason")).into(),
        )),

        // ── todo ─────────────────────────────────────────────────────────
        "normalize_todos" => Ok(Value::Array(normalize_todos(
            payload.get("raw").unwrap_or(&Value::Null),
            bool_arg(payload, "restoring", false),
            bool_arg(payload, "board_projection", false),
        )?)),
        "incomplete_todos" => Ok(Value::Array(incomplete_todos(
            payload.get("todos").unwrap_or(&Value::Null),
        ))),
        "render_todo_list" => Ok(Value::String(render_todo_list(
            payload.get("todos").unwrap_or(&Value::Null),
        ))),
        "normalise_todo_state" => normalise_state(
            payload.get("raw").unwrap_or(&Value::Null),
            payload.get("legacy_todos"),
        ),
        "board_todo_state" => board_todo_state(
            payload.get("state").unwrap_or(&Value::Null),
            payload.get("todos").unwrap_or(&Value::Null),
            payload.get("explanation").unwrap_or(&Value::Null),
            payload.get("binding_revision").unwrap_or(&Value::Null),
            payload.get("revision").unwrap_or(&Value::Null),
        ),
        "apply_todo_operation" | "todo" => apply_todo_operation(
            payload.get("current_state").unwrap_or(&Value::Null),
            payload.get("fn_args").unwrap_or(&Value::Null),
        ),
        "todo_list_command_name" => {
            let args = payload
                .get("args")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(todo_list_command_name(&args)))
        }
        "render_todo_snapshot" => Ok(Value::String(render_todo_snapshot(
            payload.get("state").unwrap_or(&Value::Null),
            opt_str_arg(payload, "explanation_label").unwrap_or("Explanation"),
        ))),
        "todo_result_text" => Ok(Value::String(result_text(
            payload.get("outcome").unwrap_or(&Value::Null),
        ))),
        "compact_todo_rounds_for_replay" => Ok(Value::Array(compact_todo_rounds_for_replay(
            &vec_arg(payload, "rounds"),
        ))),

        // ── programmatic, program_contract & user_action ─────────────────
        "programmatic_output_schema" => Ok(programmatic_output_schema()),
        "local_programmatic_tool_names" => Ok(json!(local_programmatic_tool_names(&vec_arg(
            payload, "tools"
        )))),
        "programmatic_tier" => Ok(Value::String(
            programmatic_tier(
                opt_str_arg(payload, "requested").unwrap_or("on"),
                str_arg(payload, "env_override"),
            )
            .into(),
        )),
        "local_ptc_guidance" => Ok(Value::String(local_ptc_guidance(str_arg(payload, "tier")))),
        "truncate_utf8" => {
            let (text, truncated) =
                truncate_utf8(str_arg(payload, "value"), i64_arg(payload, "max_bytes", 0));
            Ok(json!({"text": text, "truncated": truncated}))
        }
        "text_lane_content" => Ok(text_lane_content(
            payload.get("content").unwrap_or(&Value::Null),
        )),
        "encode_programmatic_output" => {
            let (encoded, consumed, truncated) = encode_programmatic_output(
                payload.get("content").unwrap_or(&Value::Null),
                opt_i64_arg(payload, "max_bytes"),
            );
            Ok(json!({"text": encoded, "consumed": consumed, "truncated": truncated}))
        }
        "split_batch_limits" => Ok(Value::Object(split_batch_limits(
            i64_arg(payload, "remaining", 0).max(0) as usize,
            &string_vec_arg(payload, "call_ids"),
        ))),
        "programmatic_budget_new" => Ok(programmatic_budget_new(i64_arg(
            payload,
            "max_bytes",
            0,
        ))),
        "programmatic_budget_begin" => Ok(programmatic_budget_begin(
            payload.get("state").unwrap_or(&Value::Null),
            &vec_arg(payload, "call_ids"),
        )),
        "programmatic_budget_commit" => Ok(programmatic_budget_commit(
            payload.get("state").unwrap_or(&Value::Null),
            &vec_arg(payload, "deliveries"),
        )),

        "catalog_search_arguments" => Ok(Value::Array(catalog_search_arguments(&vec_arg(
            payload, "args",
        ))?)),
        "observation_payload" => observation_payload(
            payload.get("reason").unwrap_or(&Value::Null),
            payload.get("data").unwrap_or(&Value::Null),
        ),
        "program_backend" => {
            let run = payload
                .get("run")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(program_backend(&run)))
        }
        "called_tool" => Ok(Value::String(called_tool(
            str_arg(payload, "name"),
            payload.get("arguments").unwrap_or(&Value::Null),
            str_arg(payload, "mcp_read_tool_name"),
            str_arg(payload, "mcp_write_tool_name"),
        ))),
        "requirement_scope" => Ok(Value::String(requirement_scope(
            str_arg(payload, "name"),
            payload.get("arguments").unwrap_or(&Value::Null),
            str_arg(payload, "mcp_read_tool_name"),
            str_arg(payload, "mcp_write_tool_name"),
        ))),
        "parse_user_action_requirement" => {
            match parse_user_action_requirement(
                str_arg(payload, "name"),
                payload.get("arguments").unwrap_or(&Value::Null),
                str_arg(payload, "structured_json"),
                str_arg(payload, "mcp_read_tool_name"),
                str_arg(payload, "mcp_write_tool_name"),
            ) {
                Some(v) => Ok(v),
                None => Ok(Value::Null),
            }
        }

        // ── process_environment, restart_effect_class, tool_env, plugins ─
        "is_sensitive_inherited_env" => Ok(Value::Bool(is_sensitive_inherited_env(str_arg(
            payload, "name",
        )))),
        "filter_inherited_child_environment" => {
            let env = payload
                .get("environ")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Object(filter_inherited_child_environment(&env)))
        }
        "validate_environment" => {
            let env = payload
                .get("environ")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            validate_environment(&env)?;
            Ok(Value::Bool(true))
        }
        "merge_tool_path" => Ok(Value::String(merge_tool_path(
            &string_vec_arg(payload, "bins"),
            str_arg(payload, "existing"),
            opt_str_arg(payload, "path_sep").unwrap_or(":"),
        ))),
        "invokes_package_installer" => Ok(Value::Bool(invokes_package_installer(str_arg(
            payload, "command",
        )))),
        "posix_normpath" => Ok(Value::String(posix_normpath(str_arg(payload, "path")))),
        "resolve_posix_path" => Ok(Value::String(resolve_posix_path(
            str_arg(payload, "base"),
            str_arg(payload, "value"),
        ))),
        "path_inside_root" => Ok(Value::Bool(path_inside_root(
            str_arg(payload, "path"),
            str_arg(payload, "root"),
        ))),
        "is_test_run" => Ok(Value::Bool(is_test_run(&string_vec_arg(payload, "words")))),
        "classify_segment_decision" => {
            let (cls, next_cwd) = classify_segment_decision(
                &string_vec_arg(payload, "words"),
                &string_vec_arg(payload, "targets"),
                bool_arg(payload, "complete", false),
                str_arg(payload, "cwd"),
                str_arg(payload, "worktree"),
                opt_str_arg(payload, "git_subcommand"),
                opt_str_arg(payload, "git_verdict"),
                bool_arg(payload, "is_readonly_cmd", false),
                bool_arg(payload, "is_destructive_cmd", false),
            );
            Ok(json!({"class": cls, "cwd": next_cwd}))
        }
        "aggregate_segment_classes" => Ok(Value::String(
            aggregate_segment_classes(&string_vec_arg(payload, "classes")).into(),
        )),
        "require_handoff_id" => Ok(Value::String(require_handoff_id(
            payload.get("value").unwrap_or(&Value::Null),
            str_arg(payload, "field"),
            i64_arg(payload, "max_chars", 128).max(0) as usize,
        )?)),
        "validate_custom_tool_spec" => validate_custom_tool_spec(
            payload.get("raw").unwrap_or(&Value::Null),
            i64_arg(payload, "idx", 0).max(0) as usize,
            &string_set_arg(payload, "builtins"),
            bool_arg(payload, "allow_sandbox", false),
        ),
        "validate_custom_tool_specs" => validate_custom_tool_specs(
            &vec_arg(payload, "tools"),
            i64_arg(payload, "max_tools", 0),
            i64_arg(payload, "total_bytes", 0),
            i64_arg(payload, "max_total_schema_bytes", 0),
            &string_set_arg(payload, "builtins"),
            bool_arg(payload, "allow_sandbox", false),
        ),
        "parse_plugin_spec" => {
            match parse_plugin_spec(payload.get("value").unwrap_or(&Value::Null)) {
                Some(list) => Ok(json!(list)),
                None => Ok(Value::Null),
            }
        }
        "resolve_enabled_plugins" => {
            let cfg = payload
                .get("cfg")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            match resolve_enabled_plugins(&cfg, opt_str_arg(payload, "default_env")) {
                Some(list) => Ok(json!(list)),
                None => Ok(Value::Null),
            }
        }

        // ── tool_lifecycle (prefix-stable add/delete/baseline/delta) ─────
        "normalize_disabled_tools" => Ok(json!(normalize_disabled_tools(
            payload.get("disabled_tools").unwrap_or(&Value::Null)
        ))),
        "matching_disabled_rule" => {
            let rules = normalize_disabled_tools(
                payload.get("disabled_tools").unwrap_or(&Value::Null),
            );
            Ok(match matching_disabled_rule(
                str_arg(payload, "name"),
                str_arg(payload, "namespace"),
                &rules,
            ) {
                Some(rule) => Value::String(rule),
                None => Value::Null,
            })
        }
        "is_tool_disabled" => {
            let rules = normalize_disabled_tools(
                payload.get("disabled_tools").unwrap_or(&Value::Null),
            );
            Ok(Value::Bool(is_tool_disabled(
                str_arg(payload, "name"),
                str_arg(payload, "namespace"),
                &rules,
            )))
        }
        "validate_tool_wire_baseline" => Ok(validate_tool_wire_baseline(
            payload.get("slot").unwrap_or(&Value::Null),
            i64_arg(payload, "owner_user_id", 0),
            str_arg(payload, "conversation_id"),
            str_arg(payload, "compaction_boundary"),
        )
        .unwrap_or(Value::Null)),
        "build_tool_wire_baseline" => Ok(build_tool_wire_baseline(
            i64_arg(payload, "owner_user_id", 0),
            str_arg(payload, "conversation_id"),
            str_arg(payload, "compaction_boundary"),
            &string_vec_arg(payload, "wire_names"),
            &string_vec_arg(payload, "executable_names"),
            &string_vec_arg(payload, "disabled_tools"),
            bool_arg(payload, "plan_mode", false),
        )),
        "reconcile_tool_lifecycle" => Ok(reconcile_tool_lifecycle(payload)),
        "compute_tool_catalog_delta" => Ok(compute_tool_catalog_delta(payload)),
        "disabled_tool_search_availability" => {
            let rules = normalize_disabled_tools(
                payload.get("disabled_tools").unwrap_or(&Value::Null),
            );
            let disabled_catalog = string_vec_arg(payload, "disabled_catalog_names");
            let ns_map = payload
                .get("namespace_by_name")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!(disabled_tool_search_availability(
                str_arg(payload, "query"),
                str_arg(payload, "namespace"),
                &rules,
                &disabled_catalog,
                &ns_map,
            )))
        }

        // ── Wave 14E: Canonical Tool Schema Catalog ──
        "tool_catalog_produce" => produce_catalog(payload),
        "tool_catalog_browser" => browser_catalog(payload.get("read_target_schema")),
        "tool_catalog_browser_site_tool" => {
            browser_site_tool(&string_vec_arg(payload, "hints"))
        }
        "tool_catalog_project" => project_catalog(
            str_arg(payload, "handoff"),
            str_arg(payload, "stop"),
        ),
        "project_retired_edit_operation_error" => Ok(
            match project_retired_edit_operation_error(
                payload.get("operation").unwrap_or(&Value::Null),
            ) {
                Some(s) => Value::String(s),
                None => Value::Null,
            },
        ),
        "project_run_command_directory_error" => {
            let empty = Map::new();
            let args = payload
                .get("arguments")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(match project_run_command_directory_error(args) {
                Some((k, msg)) => json!([k, msg]),
                None => Value::Null,
            })
        }
        "tool_catalog_coordinator" => coordinator_catalog(payload),
        "tool_catalog_static" => static_module_catalog(str_arg(payload, "module")),
        "search_render_vertical_section" => {
            let domains = payload
                .get("domains")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::String(search_render_vertical_section(domains)))
        }
        "search_tool_schema" => {
            let domains = payload
                .get("domains")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            search_tool_schema(domains)
        }
        "poll_coordinator_tool" => poll_coordinator_tool(),

        // ── Wave 14E: Registry Core & Deep Tools Part 2 ──
        "registry_builtin_specs" => builtin_specs_catalog(),
        "registry_optional_specs" => optional_specs_catalog(),
        "registry_bundled_aliases" => bundled_discovery_aliases(),
        "registry_bundled_plugin_availability" => bundled_plugin_search_availability(payload),
        "registry_validate_spec_registration" => validate_tool_spec_registration(payload),
        "registry_validate_spec_selection" => validate_spec_selection(payload),
        "registry_declared_effect_recovery" => Ok(declared_effect_recovery(payload)),
        "registry_plan_spec_contribution" => plan_spec_contribution(payload),
        "registry_build_inventory_rows" => build_tool_inventory_rows(payload),

        "gateway_budget_preflight" => gateway_budget_preflight(payload),
        "gateway_sanitize_wire_batch" => gateway_sanitize_wire_batch(payload),
        "gateway_plan_local_wire" => gateway_plan_local_wire(payload),
        "gateway_plan_ptc_wire" => gateway_plan_ptc_wire(payload),
        "gateway_prepare_execute_request" => gateway_prepare_execute_request(payload),

        "env_caps_section_schema" => Ok(env_caps_section_schema()),
        "env_caps_public_section" => Ok(env_caps_public_section(payload)),
        "env_caps_missing" => {
            let reqs: HashSet<String> = string_vec_arg(payload, "requirements").into_iter().collect();
            let empty = Map::new();
            let unavail = payload.get("unavailable").and_then(Value::as_object).unwrap_or(&empty);
            Ok(json!(env_caps_missing(&reqs, unavail)))
        }
        "env_caps_unavailable_tool" => Ok(env_caps_unavailable_tool(payload)),
        "env_caps_search_availability" => Ok(env_caps_search_availability(payload)),

        "decoded_artifact_result_schema" => Ok(decoded_artifact_result_schema(str_arg(payload, "operation"))),
        "tool_result_artifact_contracts_data" => Ok(tool_result_artifact_contracts_data(payload)),

        "program_results_validate_query" => {
            program_results_validate_query(payload.get("query").unwrap_or(&Value::Null))
        }
        "program_results_validate_selector" => program_results_validate_selector(
            payload.get("selector").unwrap_or(&Value::Null),
            payload.get("arguments").unwrap_or(&Value::Null),
        ),
        "program_results_unavailable" => Ok(program_results_unavailable(
            payload.get("name").unwrap_or(&Value::Null),
            str_arg(payload, "reason"),
        )),
        "program_results_binding" => Ok(program_results_binding(payload)),
        "program_results_snapshot_json_type" => {
            Ok(program_results_snapshot_json_type(str_arg(payload, "source")))
        }

        "result_value_text_chunks" => Ok(json!(result_value_text_chunks(
            str_arg(payload, "text"),
            i64_arg(payload, "max_chunk_bytes", 4 * 1024 * 1024).max(1) as usize,
        ))),
        "result_value_capture_mcp" => Ok(result_value_capture_mcp(payload)),
        "rich_response_build_tools" => Ok(rich_response_build_tools(
            payload.get("raw_schema").unwrap_or(&Value::Null),
        )),

        _ => Err(ToolsError::value_error(format!(
            "unknown tofu-tools op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatches_core_rpc_operations() {
        let mut state = RpcState::new();
        let ver = dispatch_op(&mut state, "version", &json!({})).unwrap();
        assert_eq!(ver["crate"], "tofu-tools");
        assert_eq!(ver["libpython"], false);

        let canon = dispatch_op(
            &mut state,
            "canonicalize",
            &json!({"tool": {"function": {"name": "t"}, "type": "function"}}),
        )
        .unwrap();
        assert_eq!(canon["changed"], true);

        let meta = dispatch_op(
            &mut state,
            "meta",
            &json!({"fn_name": "run_command", "fn_args": {"command": "ls"}, "tool_content": "$ ls\na\n[exit code: 0]\n"}),
        )
        .unwrap();
        assert_eq!(meta["badge"], "done");
    }
}
