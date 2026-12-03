//! Top-level `lib/storage/*.py` pure-Rust domain modules.

pub mod boundary;
pub mod capabilities;
pub mod connection_file;
pub mod fastpath;
pub mod lifecycle;
pub mod manifest;
pub mod mcp_declarations;
pub mod misc;
pub mod model_continuation;
pub mod preflight;
pub mod projection_pages;
pub mod projection_paths;
pub mod runtime_ops;
pub mod supervisor_ops;

use serde_json::Value;

use crate::rpc::{RpcError, RpcResult, RpcState};

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        // manifest
        "storage.manifest.validate" => manifest::validate_manifest(payload),
        "storage.manifest.validate_document" => manifest::validate_document(payload),
        // connection_file
        "storage.connection_file.validate" => connection_file::op_validate(payload),
        "storage.connection_file.read" => connection_file::op_read(payload),
        "storage.connection_file.write" => connection_file::op_write(payload),
        "storage.connection_file.remove" => connection_file::op_remove(payload),
        // turn_projection_pages
        "storage.projection_pages.page" => projection_pages::op_page(payload),
        "storage.projection_pages.check_page" => projection_pages::op_check_page(payload),
        "storage.projection_pages.page_revisions" => projection_pages::op_page_revisions(payload),
        "storage.projection_pages.reassemble" => projection_pages::op_reassemble(payload),
        // storage_capabilities
        "storage.capabilities.describe_mount" => capabilities::op_describe_mount(payload),
        "storage.capabilities.probe_primitives" => capabilities::op_probe_primitives(payload),
        "storage.capabilities.plan" => capabilities::op_plan_storage(payload),
        "storage.capabilities.report_digest" => capabilities::op_report_digest(payload),
        // storage_boundary
        "storage.boundary.prepare_scan" => boundary::op_prepare_scan(payload),
        "storage.boundary.finalize_scan" => boundary::op_finalize_scan(payload),
        "storage.boundary.list_strict_files" => boundary::op_list_strict_files(payload),
        "storage.boundary.finalize_strict_inventory" => {
            boundary::op_finalize_strict_inventory(payload)
        }
        "storage.boundary.mentions_marker" => boundary::op_mentions_marker(payload),
        "storage.boundary.check_database_receiver" => boundary::op_check_database_receiver(payload),
        "storage.boundary.parse_owner_record" => boundary::op_parse_owner_record(payload),
        "storage.boundary.format_report" => boundary::op_format_report(payload),
        // projection_paths
        "storage.projection_paths.namespace_identity" => {
            projection_paths::op_namespace_identity(payload)
        }
        "storage.projection_paths.validate_dir" => projection_paths::op_validate_dir(payload),
        "storage.projection_paths.check_capacity" => projection_paths::op_check_capacity(payload),
        "storage.projection_paths.read_owner" => projection_paths::op_read_owner(payload),
        "storage.projection_paths.record_owner" => projection_paths::op_record_owner(payload),
        "storage.projection_paths.prepare_dir" => projection_paths::op_prepare_dir(payload),
        "storage.projection_paths.write_settings_file" => {
            projection_paths::op_write_settings_file(payload)
        }
        // mcp_declarations
        "storage.mcp.pack_wire" => mcp_declarations::op_pack_wire(payload),
        "storage.mcp.unpack_wire" => mcp_declarations::op_unpack_wire(payload),
        "storage.mcp.validate_slot" => mcp_declarations::op_validate_slot(payload),
        "storage.mcp.extract_wire_text" => mcp_declarations::op_extract_wire_text(payload),
        "storage.mcp.compact_slot" => mcp_declarations::op_compact_slot(payload),
        // model_continuation
        "storage.continuation.project_for_context" => {
            model_continuation::op_project_for_context(payload)
        }
        "storage.continuation.projections_equal" => {
            model_continuation::op_projections_equal(payload)
        }
        "storage.continuation.settled_witness" => model_continuation::op_settled_witness(payload),
        "storage.continuation.encode_projection" => {
            model_continuation::op_encode_projection(payload)
        }
        // preflight
        "storage.preflight.validate_owner" => preflight::op_validate_owner(payload),
        "storage.preflight.validate_locator" => preflight::op_validate_locator(payload),
        "storage.preflight.run_fs_probe" => preflight::op_run_fs_probe(payload),
        // misc small modules
        "storage.startup_control.encode" => misc::op_startup_control_encode(payload),
        "storage.startup_control.parse" => misc::op_startup_control_parse(payload),
        "storage.replay_cache.key" => misc::op_replay_cache_key(payload),
        "storage.replay_cache.read" => misc::op_replay_cache_read(payload),
        "storage.replay_cache.encode_and_evict" => misc::op_replay_cache_encode_and_evict(payload),
        "storage.startup_budget.compute" => misc::op_startup_budget(payload),
        "storage.volume_class.classify_mounts" => misc::op_classify_mounts(payload),
        "storage.worker_process.parse" => misc::op_parse_worker_process(payload),
        "storage.checkpoint_control.validate_capabilities" => {
            misc::op_checkpoint_validate_capabilities(payload)
        }
        "storage.checkpoint_control.validate_control" => {
            misc::op_checkpoint_validate_control(payload)
        }
        "storage.worker_wake.validate" => misc::op_worker_wake_validate(payload),
        "storage.worker_execution.witness" => misc::op_worker_execution_witness(payload),
        "storage.event_composition.budget" => misc::op_event_composition_budget(payload),
        "storage.fastpath_settings.retained_front" => misc::op_fastpath_retained_front(payload),
        "storage.fastpath_settings.validate_launch_constraints" => {
            misc::op_fastpath_validate_launch_constraints(payload)
        }
        // fastpath (native_fastpath_auto)
        "storage.fastpath.launch_inputs" => fastpath::op_launch_inputs(payload),
        "storage.fastpath.read_marker" => fastpath::op_read_marker(payload),
        "storage.fastpath.measure_fsync_us" => fastpath::op_measure_fsync_us(payload),
        "storage.fastpath.measure_publish_us" => fastpath::op_measure_publish_us(payload),
        "storage.fastpath.engine_admits" => fastpath::op_engine_admits(payload),
        "storage.fastpath.take_census" => fastpath::op_take_census(payload),
        "storage.fastpath.activation_seconds" => fastpath::op_activation_seconds(payload),
        "storage.fastpath.inode_check" => fastpath::op_inode_check(payload),
        "storage.fastpath.headroom_status" => fastpath::op_headroom_status(payload),
        "storage.fastpath.placement_detail" => fastpath::op_placement_detail(payload),
        "storage.fastpath.projection_admission" => fastpath::op_projection_admission(payload),
        "storage.fastpath.record_launch" => fastpath::op_record_launch(payload),
        "storage.fastpath.exit_reason" => fastpath::op_exit_reason(payload),
        "storage.fastpath.may_seed" => fastpath::op_may_seed(payload),
        "storage.fastpath.retire_projection_copy" => fastpath::op_retire_projection_copy(payload),
        "storage.fastpath.plan_launch_pre" => fastpath::op_plan_launch_pre(payload),
        "storage.fastpath.plan_launch_mid" => fastpath::op_plan_launch_mid(payload),
        "storage.fastpath.plan_launch_speedup" => fastpath::op_plan_launch_speedup(payload),
        "storage.fastpath.reclaim_projections" => fastpath::op_reclaim_projections(payload),
        "storage.fastpath.forget_owner_markers" => fastpath::op_forget_owner_markers(payload),
        "storage.fastpath.exit_init_journal" => fastpath::op_exit_init_journal(payload),
        "storage.fastpath.exit_finish_swap" => fastpath::op_exit_finish_swap(payload),
        // supervisor_ops (supervisor, admitted_engine, native_launch)
        "storage.supervisor.classify_stderr" => supervisor_ops::op_classify_stderr(payload),
        "storage.supervisor.liveness_config" => supervisor_ops::op_liveness_config(payload),
        "storage.supervisor.startup_deadline" => lifecycle::op_startup_deadline(payload),
        "storage.supervisor.liveness_streak" => lifecycle::op_liveness_streak(payload),
        "storage.supervisor.configured_transport" => {
            lifecycle::op_configured_transport(payload)
        }
        "storage.supervisor.resolve_transport" => lifecycle::op_resolve_transport(payload),
        "storage.supervisor.engine_kernel_wait" => supervisor_ops::op_engine_kernel_wait(payload),
        "storage.supervisor.native_crash_hint" => supervisor_ops::op_native_crash_hint(payload),
        "storage.supervisor.kernel_wait_evidence" => {
            supervisor_ops::op_kernel_wait_evidence(payload)
        }
        "storage.supervisor.sidecar_pin" => supervisor_ops::op_sidecar_pin(payload),
        "storage.supervisor.deployment_record" => supervisor_ops::op_deployment_record(payload),
        "storage.supervisor.artifact_sample_digest" => {
            supervisor_ops::op_artifact_sample_digest(payload)
        }
        "storage.supervisor.validate_startup_envelope" => {
            supervisor_ops::op_validate_startup_envelope(payload)
        }
        "storage.supervisor.verify_startup_health" => {
            supervisor_ops::op_verify_startup_health(payload)
        }
        "storage.supervisor.attached_confirmation" => {
            supervisor_ops::op_attached_confirmation(payload)
        }
        "storage.admitted_engine.digest_file" => supervisor_ops::op_admitted_digest_file(payload),
        "storage.admitted_engine.collect" => supervisor_ops::op_admitted_collect(payload),
        "storage.native_launch.durability" => supervisor_ops::op_native_launch_durability(payload),
        "storage.native_launch.fastpath_args" => {
            supervisor_ops::op_native_launch_fastpath_args(payload)
        }
        // runtime_ops (runtime, event_batcher)
        "storage.runtime.breaker_config" => runtime_ops::op_breaker_config(payload),
        "storage.runtime.next_restart_delay" => runtime_ops::op_next_restart_delay(payload),
        "storage.runtime.status_snapshot" => runtime_ops::op_status_snapshot(payload),
        "storage.runtime.unavailable_state" => runtime_ops::op_unavailable_state(payload),
        "storage.event_batcher.quantiles" => runtime_ops::op_event_batcher_quantiles(payload),
        _ => Err(RpcError::value(format!("unknown storage op: {op}"))),
    }
}
