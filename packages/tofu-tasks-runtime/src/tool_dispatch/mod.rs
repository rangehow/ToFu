//! Pure-Rust tool dispatch engine (`lib/tasks_pkg/tool_dispatch/`).

pub mod approval;
pub mod flags_labels_repair;
pub mod ordering_reuse;
pub mod parse_pipeline;
pub mod pipeline_plan;

use serde_json::{json, Value};

use crate::rpc::RpcError;

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        // ── approval.rs ──
        "dispatch.approval_enricher_names" => Ok(json!(approval::APPROVAL_ENRICHER_NAMES)),
        "dispatch.approval_enrich" => approval::enrich_approval_metadata(payload),
        "dispatch.approval_enrich_file_recovery" => Ok(approval::enrich_file_recovery(payload)),
        "dispatch.approval_receipt_check" => Ok(approval::check_approval_receipt(payload)),

        // ── flags_labels_repair.rs ──
        "dispatch.tool_exec_labels" => {
            let map: serde_json::Map<String, Value> = flags_labels_repair::TOOL_EXEC_LABELS
                .iter()
                .map(|&(k, v)| (k.to_string(), Value::String(v.to_string())))
                .collect();
            Ok(Value::Object(map))
        }
        "dispatch.tool_label" => {
            let tn = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(flags_labels_repair::tool_label(tn)))
        }
        "dispatch.tool_exec_phase_detail" => {
            let names: Vec<String> = payload
                .get("tool_names")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::String(flags_labels_repair::tool_exec_phase_detail(
                &names,
            )))
        }
        "dispatch.known_tool_names" => Ok(json!(flags_labels_repair::known_tool_names(payload))),
        "dispatch.build_repair_summary" => Ok(flags_labels_repair::build_repair_summary(payload)),
        "dispatch.call_id_signature" => {
            let name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let args = payload
                .get("fn_args")
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            Ok(Value::String(approval::call_id_signature(name, &args)))
        }
        "dispatch.make_cache_key" => {
            let name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let args = payload
                .get("fn_args")
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            Ok(Value::String(flags_labels_repair::make_cache_key(
                name, &args,
            )))
        }
        "dispatch.batch_is_effect_free" => Ok(Value::Bool(
            flags_labels_repair::batch_is_effect_free(payload),
        )),
        "dispatch.build_gateway_direct_siblings" => {
            Ok(flags_labels_repair::build_gateway_direct_siblings(payload))
        }
        "dispatch.normalize_call_id_receipts" => {
            Ok(flags_labels_repair::normalize_call_id_receipts(payload))
        }
        "dispatch.build_cache_hit_meta" => Ok(flags_labels_repair::build_cache_hit_meta(payload)),
        "dispatch.unchanged_project" => Ok(flags_labels_repair::unchanged_project(payload)),
        "dispatch.unchanged_build_entry" => Ok(flags_labels_repair::unchanged_build_entry(payload)),
        "dispatch.unchanged_state_key" => {
            let name = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = payload
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            Ok(Value::String(flags_labels_repair::unchanged_state_key(
                name, &args,
            )))
        }

        // ── ordering_reuse.rs ──
        "dispatch.mutation_paths" => {
            let empty = serde_json::Map::new();
            let args = payload
                .get("arguments")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(json!(ordering_reuse::mutation_paths(args)))
        }
        "dispatch.call_predecessors" => Ok(ordering_reuse::call_predecessors(payload)),
        "dispatch.has_ordering_keys" => Ok(Value::Bool(ordering_reuse::has_ordering_keys(payload))),
        "dispatch.plan_cached_presentation" => {
            Ok(ordering_reuse::plan_cached_presentation(payload))
        }
        "dispatch.speculative_admission_policy_ok" => Ok(Value::Bool(
            ordering_reuse::speculative_admission_policy_ok(payload),
        )),

        // ── parse_pipeline.rs ──
        "dispatch.tool_round_arguments" => {
            Ok(Value::String(parse_pipeline::tool_round_arguments(payload)))
        }
        "dispatch.format_parse_rejection" => Ok(parse_pipeline::format_parse_rejection(payload)),
        "dispatch.search_results_append" => {
            Ok(json!(parse_pipeline::search_results_append(payload)))
        }
        "dispatch.bounded_search_results_text" => Ok(Value::String(
            parse_pipeline::bounded_search_results_text(payload),
        )),
        "dispatch.screenshot_display_content" => {
            Ok(parse_pipeline::screenshot_display_content(payload))
        }
        "dispatch.build_screenshot_message" => {
            Ok(parse_pipeline::build_screenshot_message(payload))
        }
        "dispatch.mcp_image_blocks_for_model" => {
            Ok(parse_pipeline::mcp_image_blocks_for_model(payload))
        }
        "dispatch.declared_parallel_names" => parse_pipeline::declared_parallel_names(payload),
        "dispatch.qualified_call_predecessors" => {
            Ok(parse_pipeline::qualified_call_predecessors(payload))
        }
        "dispatch.collect_used_tool_call_ids" => {
            Ok(json!(parse_pipeline::collect_used_tool_call_ids(payload)))
        }
        "dispatch.missing_tool_result_spec" => {
            Ok(parse_pipeline::missing_tool_result_spec(payload))
        }
        "dispatch.tool_result_recovery_policy" => Ok(Value::String(
            parse_pipeline::tool_result_recovery_policy(payload),
        )),
        "dispatch.source_retry_safe" => Ok(Value::Bool(parse_pipeline::source_retry_safe(payload))),
        "dispatch.blocked_multi_agent_write" => Ok(Value::String(
            parse_pipeline::blocked_multi_agent_write(payload),
        )),

        // ── pipeline_plan.rs ──
        "dispatch.plan_tool_settlement"
        | "dispatch.plan_cache_sync"
        | "dispatch.eval_approval_policy"
        | "dispatch.plan_approval_rejection"
        | "dispatch.plan_aggregate_budget_updates"
        | "dispatch.plan_ordered_tool_replay"
        | "dispatch.plan_authority_rejection"
        | "dispatch.plan_call_id_repair"
        | "dispatch.plan_screenshot_replay_projection"
        | "dispatch.plan_parse_and_hook_rejection"
        | "dispatch.is_unbounded_occurrence"
        | "dispatch.post_tool_snapshot_enabled"
        | "dispatch.bounded_env_int"
        | "dispatch.collect_search_evidence_texts"
        | "dispatch.plan_parse_tool_calls_preflight"
        | "dispatch.plan_tool_round_stamps"
        | "dispatch.plan_cache_trim"
        | "dispatch.plan_project_cache_invalidation"
        | "dispatch.unpack_cache_entry"
        | "dispatch.resolve_task_partitions"
        | "dispatch.build_reusable_receipt_entry"
        | "dispatch.classify_tool_failure_log"
        | "dispatch.is_programmatic_batch"
        | "dispatch.approval_mint_receipt"
        | "dispatch.approval_plan_handle_outcome"
        | "dispatch.prefetch_identity"
        | "dispatch.plan_tool_heartbeat"
        | "dispatch.unchanged_evict_plan"
        | "dispatch.plan_cache_reuse"
        | "dispatch.plan_api_preview_and_withdraw"
        | "dispatch.mutation_paths_clean" => pipeline_plan::dispatch_pipeline_plan(op, payload),

        _ => Err(RpcError::unknown_op(op)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_enrich_covers_special_and_fallback() {
        let out = approval::enrich_approval_metadata(&json!({
            "approval_meta": { "approvalId": "a1", "toolName": "write_file", "path": "x.py", "description": "" },
            "fn_name": "write_file",
            "fn_args": { "path": "x.py", "content": "a\nb\nc" }
        }))
        .unwrap();
        assert_eq!(out["contentLines"], 3);
        assert_eq!(out["contentChars"], 5);

        let fallback = approval::enrich_approval_metadata(&json!({
            "approval_meta": {},
            "fn_name": "custom_plugin_write",
            "fn_args": { "target": "/tmp/foo" }
        }))
        .unwrap();
        assert!(fallback["riskFields"][0]["value"]
            .as_str()
            .unwrap()
            .contains("/tmp/foo"));
    }

    #[test]
    fn ordering_detects_same_file_and_wildcard_browser() {
        let preds = ordering_reuse::call_predecessors(&json!({
            "write_tools": ["write_file", "browser_click"],
            "items": [
                { "call_id": "c1", "name": "write_file", "arguments": { "path": "a.txt" } },
                { "call_id": "c2", "name": "write_file", "arguments": { "path": "b.txt" } },
                { "call_id": "c3", "name": "write_file", "arguments": { "path": "a.txt" } },
                { "call_id": "c4", "name": "browser_click", "arguments": { "tab_id": 1 } },
                { "call_id": "c5", "name": "browser_click", "arguments": {} }
            ]
        }));
        assert_eq!(preds["c1"], json!([]));
        assert_eq!(preds["c2"], json!([]));
        assert_eq!(preds["c3"], json!(["c1"]));
        assert_eq!(preds["c5"], json!(["c4"]));
    }

    #[test]
    fn search_results_budget_truncates_utf8_safely() {
        let big = "中文".repeat(60_000);
        let kept = parse_pipeline::search_results_append(&json!({
            "results": [],
            "text": big,
            "max_bytes": 1000
        }));
        assert_eq!(kept.len(), 1);
        assert!(kept[0].len() <= 1000);
        assert!(kept[0].contains("truncated"));
    }
}
