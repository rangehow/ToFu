//! Pure-Rust context composer domain engine.

pub mod allowance_checklist_injections;
pub mod clock_policy_compact;
pub mod providers_assembly;
pub mod registry;
pub mod render_and_inspect;
pub mod sections;
pub mod task_state;

use serde_json::Value;

use crate::rpc::RpcError;

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "context.registry_specs"
        | "context.note_display_policies"
        | "context.validate_instance" => registry::dispatch_registry(op, payload),

        "context.visible_clock_date"
        | "context.policy_carrier"
        | "context.migrate_policy_prefix"
        | "context.compact_context_snapshots"
        | "context.managed_block_hashes" => {
            clock_policy_compact::dispatch_clock_policy_compact(op, payload)
        }

        "context.derive_task_state_snapshot" => task_state::derive_task_state_snapshot(payload),

        "context.render_allowance"
        | "context.compact_allowance"
        | "context.allowance_notice_decision"
        | "context.checklist_snapshot_body"
        | "context.checklist_accepted_result"
        | "context.checklist_board_result_visible"
        | "context.checklist_gateway_result_visible"
        | "context.checklist_complete_carrier"
        | "context.checklist_evidence_index"
        | "context.can_append_injection"
        | "context.merge_manifest_rows"
        | "context.plan_append_injection"
        | "context.filter_diagnostic_row" => {
            allowance_checklist_injections::dispatch_allowance_checklist_injections(op, payload)
        }

        "context.envelope"
        | "context.unwrap_reminder"
        | "context.amalgamate_tail"
        | "context.prepare_candidates"
        | "context.reconcile_snapshots"
        | "context.partition_and_commit"
        | "context.finish_manifest"
        | "context.build_plan_segments"
        | "context.sort_optional_budget"
        | "context.inspect_context_build"
        | "context.compare_context_finalize"
        | "context.lineage_cache_observation"
        | "context.format_memory_guidance"
        | "context.format_project_presence"
        | "context.format_deferred_capabilities"
        | "context.format_disclosed_tools_delta"
        | "context.format_environment_addendum"
        | "context.format_project_path_change"
        | "context.programmatic_input_literal"
        | "context.scan_sections" => render_and_inspect::dispatch_render_and_inspect(op, payload),

        "context.eval_provider_capabilities"
        | "context.assemble_provider_blocks"
        | "context.collect_deferred_capabilities"
        | "context.extract_disclosed_tool_names"
        | "context.format_owner_devices_env"
        | "context.format_programmatic_inputs"
        | "context.tail_transition"
        | "context.resolve_context_policy"
        | "context.plan_context_notes"
        | "context.render_commit_and_finish"
        | "context.checklist_reconcile"
        | "context.allowance_commit_plan"
        | "context.allowance_rerender_block"
        | "context.allowance_forecast_decision"
        | "context.inspect_lineage"
        | "context.validate_presentations_and_lookup"
        | "context.plan_working_facts_text"
        | "context.plan_turn_requirements"
        | "context.plan_injection_cleanup" => {
            providers_assembly::dispatch_providers_assembly(op, payload)
        }

        _ => Err(RpcError::value(format!("unknown context operation: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn registry_has_61_unique_specs() {
        let res = dispatch("context.registry_specs", &json!({})).unwrap();
        let specs = res["specs"].as_array().unwrap();
        assert_eq!(specs.len(), 61);
        let found = registry::lookup_block_spec("tool_catalog_delta_abcdef012345");
        assert!(found.is_some());
        assert_eq!(found.unwrap().id, "tool_catalog_delta");
    }

    #[test]
    fn clock_ignores_xml_and_fences() {
        let msgs = json!([
            {
                "role": "system",
                "content": "<example>\nCurrent date: 2020-01-01\n</example>\n```\nCurrent date: 2021-01-01\n```\nCurrent date: 2026-11-15"
            }
        ]);
        let res = dispatch("context.visible_clock_date", &json!({"messages": msgs})).unwrap();
        assert_eq!(res, json!("Current date: 2026-11-15"));
    }

    #[test]
    fn amalgamate_merges_same_authority_runs() {
        let e1 = render_and_inspect::render_envelope("a", "workflow", "s1", "hello");
        let e2 = render_and_inspect::render_envelope("b", "workflow", "s2", "world");
        let out = render_and_inspect::amalgamate_tail(&[e1, e2]);
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("[Context authority: workflow; 2 context blocks]"));
    }
}
