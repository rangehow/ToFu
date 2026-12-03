//! Pure-Rust prompt-cache tracking domain engine.

pub mod detect;
pub mod hashing;
pub mod health;
pub mod policy;
pub mod report;
pub mod round_pipeline;
pub mod wire;

use serde_json::Value;

use crate::rpc::RpcError;

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "cache.classify_break"
        | "cache.uncached_round"
        | "cache.ttl_window_s"
        | "cache.resolve_break_cause"
        | "cache.classify_verdict" => policy::dispatch_policy(op, payload),

        "cache.md5"
        | "cache.hash_system_prompt"
        | "cache.hash_tools"
        | "cache.hash_tools_per_tool"
        | "cache.diff_tool_hashes"
        | "cache.hash_prefix_fields"
        | "cache.diff_prefix_fields"
        | "cache.first_changed_prefix_index" => hashing::dispatch_hashing(op, payload),

        "cache.wire_evidence_from_usage"
        | "cache.describe_control_change"
        | "cache.detect_namespace_switch"
        | "cache.compare_durable_baseline"
        | "cache.compare_wire_evidence" => wire::dispatch_wire(op, payload),

        "cache.report_confirmed_break" => report::dispatch_report(op, payload),

        "cache.parse_round_record"
        | "cache.describe_divergence"
        | "cache.dimension_group"
        | "cache.read_share_split"
        | "cache.tally_split"
        | "cache.monitor_observe"
        | "cache.monitor_cold_group" => health::dispatch_health(op, payload),

        "cache.validated_wire_region_hash"
        | "cache.region_hash_changed"
        | "cache.prefix_mutation_fingerprints"
        | "cache.build_round_record"
        | "cache.enrich_verdict_reasons"
        | "cache.unconfirmed_round_record"
        | "cache.evaluate_break_gates"
        | "cache.durable_baseline"
        | "cache.comparable_durable_baseline"
        | "cache.baseline_fits"
        | "cache.build_l2_roi_event"
        | "cache.format_round_cache_stats"
        | "cache.aggregate_round_records" => detect::dispatch_detect(op, payload),

        "cache.detect_and_advance_round"
        | "cache.select_scope_predecessor"
        | "cache.select_scope_teardown_keys"
        | "cache.find_stale_keys"
        | "cache.select_prev_turn_read"
        | "cache.persist_validate_and_mutate"
        | "cache.apply_rewrite_notice"
        | "cache.session_stats"
        | "cache.build_pending_l2_roi"
        | "cache.compute_prefix_boundary"
        | "cache.format_diagnostics"
        | "cache.load_probe_dump_rounds" => round_pipeline::dispatch_round_pipeline(op, payload),

        _ => Err(RpcError::value(format!("unknown cache operation: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn policy_classify_and_verdict_roundtrip() {
        let r = dispatch(
            "cache.classify_break",
            &json!({
                "call_count": 2,
                "was_compaction": false,
                "prev_cache_read": 50000,
                "cache_read": 1000,
                "prev_cache_write": 5000,
                "cache_write": 49000,
                "prev_prefix_tokens": 55000
            }),
        )
        .unwrap();
        assert_eq!(r, json!([true, false, false]));

        let b = dispatch(
            "cache.classify_verdict",
            &json!({
                "verdict": {
                    "server_side": "Provider reported less prefix reuse (an upstream cache miss)"
                }
            }),
        )
        .unwrap();
        assert_eq!(b, json!("upstream_identical"));
    }

    #[test]
    fn hashing_prefix_fields_and_diff() {
        let m1 = json!([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hello"}
        ]);
        let m2 = json!([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hello edited"}
        ]);
        let h1 = dispatch(
            "cache.hash_prefix_fields",
            &json!({"messages": m1, "prefix_count": 2}),
        )
        .unwrap();
        let h2 = dispatch(
            "cache.hash_prefix_fields",
            &json!({"messages": m2, "prefix_count": 2}),
        )
        .unwrap();
        let diff = dispatch("cache.diff_prefix_fields", &json!({"old": h1, "new": h2})).unwrap();
        assert_eq!(diff, json!(["msg[1].content"]));
        let idx = dispatch(
            "cache.first_changed_prefix_index",
            &json!({"old": h1, "new": h2}),
        )
        .unwrap();
        assert_eq!(idx, json!(1));
    }

    #[test]
    fn health_parse_and_split() {
        let parsed = dispatch(
            "cache.parse_round_record",
            &json!({"line": "2026-11-01 12:00:00 INFO [CacheRoundRecord] {\"bucket\":\"no_break\",\"call\":2}"}),
        )
        .unwrap();
        assert_eq!(parsed[0], json!("2026-11-01 12:00:00"));
        assert_eq!(parsed[1]["bucket"], json!("no_break"));
    }
}
