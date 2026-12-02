//! Pure-Rust context compaction engine for ToFu (`packages/tofu-compaction`).
//!
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and zero
//! CPU/RAM-sized worker caps (Design Principle 3).

#![forbid(unsafe_code)]

pub mod anchor;
pub mod budget;
pub mod budget_v2;
pub mod builtin_steps;
pub mod cache_economics;
pub mod cache_evidence;
pub mod common;
pub mod continuity;
pub mod evidence;
pub mod handoff;
pub mod history;
pub mod layer2_helpers;
pub mod manual;
pub mod methods;
pub mod orchestration_helpers;
pub mod persist;
pub mod pipeline_resume;
pub mod prompt;
pub mod reactive;
pub mod receipt;
pub mod routing_policy;
pub mod rpc;
pub mod skills;
pub mod summary_cost;
pub mod summary_evidence;
pub mod summary_failure;
pub mod summary_policy;
pub mod tokens;
pub mod wave2_admission_resume;
pub mod wave2_budget;
pub mod wave2_compact;
pub mod wave2_steps_misc;
pub mod wave2_summary_routing;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cheap_estimate_matches_cjk_dense_and_prose() {
        assert_eq!(common::cheap_estimate_text(""), 0);
        assert_eq!(common::cheap_estimate_text("abc"), 2); // 3 // 3 + 1 = 2
        assert_eq!(common::cheap_estimate_text("你好世界"), 4);
        let repeated = "x".repeat(100);
        assert_eq!(common::cheap_estimate_text(&repeated), 100 / 3 + 1);
        let dense = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        assert_eq!(common::cheap_estimate_text(dense), dense.len());
    }

    #[test]
    fn cache_evidence_readback_transitions() {
        let obs1 = cache_evidence::next_cache_observation(
            None,
            &json!("t1"),
            &json!("claude-sonnet-4-6"),
            &json!("anthropic"),
            Some(&json!(0)),
            Some(&json!(10_000)),
        );
        assert_eq!(obs1["readbackFailures"], 0);
        let obs2 = cache_evidence::next_cache_observation(
            Some(&obs1),
            &json!("t1"),
            &json!("claude-sonnet-4-6"),
            &json!("anthropic"),
            Some(&json!(1_000)),
            Some(&json!(9_000)),
        );
        assert_eq!(obs2["readbackFailures"], 1);
        let obs3 = cache_evidence::next_cache_observation(
            Some(&obs2),
            &json!("t1"),
            &json!("claude-sonnet-4-6"),
            &json!("anthropic"),
            Some(&json!(500)),
            Some(&json!(9_500)),
        );
        assert_eq!(obs3["readbackFailures"], 2);
        let task = json!({
            "id": "t1",
            "model": "claude-sonnet-4-6",
            "provider_id": "anthropic",
            "_compactionCacheObservation": obs3,
        });
        assert!(cache_evidence::current_route_cache_cold(&task));
        assert_eq!(cache_evidence::current_warm_prefix_tokens(&task), 500);
    }

    #[test]
    fn tokens_overflow_parsing_both_shapes() {
        assert_eq!(
            tokens::parse_context_overflow("prompt is too long: 210819 tokens > 200000 maximum"),
            (Some(210_819), Some(200_000))
        );
        assert_eq!(
            tokens::parse_context_overflow(
                "This model's maximum context length is 1048565 tokens. However, you requested 1076791 tokens"
            ),
            (Some(1_076_791), Some(1_048_565))
        );
    }

    #[test]
    fn png_data_url_image_size_and_claude_tokens() {
        // Minimal 100x200 PNG IHDR header
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        raw.extend_from_slice(&13u32.to_be_bytes());
        raw.extend_from_slice(b"IHDR");
        raw.extend_from_slice(&100u32.to_be_bytes());
        raw.extend_from_slice(&200u32.to_be_bytes());
        raw.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        use base64::Engine as _;
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&raw)
        );
        assert_eq!(tokens::data_url_image_size(&url), Some((100, 200)));
        // ceil(100*200 / 750) = ceil(26.666) = 27
        assert_eq!(tokens::claude_image_tokens_from_url(&url), Some(27));
    }

    #[test]
    fn continuity_roundtrip_and_digest_verification() {
        let msgs = vec![
            json!({"role": "user", "content": "Run tests"}),
            json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "run_command", "arguments": "{\"command\":\"pytest -q\"}"}
                }]
            }),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "2 passed"}),
        ];
        let task = json!({"id": "task-1", "convId": "conv-1"});
        let (attached, digest) = continuity::attach_continuity(
            "### Objective\nRun tests",
            &msgs,
            None,
            Some(&task),
            "conv-1",
            &std::collections::HashSet::new(),
        )
        .expect("attach succeeds");
        assert_eq!(digest.len(), 64);
        assert_eq!(
            continuity::continuity_digest_from_text(&attached).unwrap(),
            digest
        );
        let handoff_msg =
            handoff::make_compaction_handoff(&attached, "mid_turn", None, "", &digest).unwrap();
        let read = continuity::read_continuity(&[handoff_msg], "conv-1")
            .unwrap()
            .expect("continuity read");
        assert_eq!(read["observations"].as_array().unwrap().len(), 1);
        assert_eq!(read["observations"][0]["type"], "test_result");
    }

    #[test]
    fn prompt_elision_keeps_all_user_parts() {
        let parts = vec![
            ("user".to_owned(), "[user] Goal 1".to_owned()),
            (
                "assistant".to_owned(),
                format!("[assistant] {}", "a".repeat(200)),
            ),
            (
                "assistant".to_owned(),
                format!("[assistant] {}", "b".repeat(200)),
            ),
            ("user".to_owned(), "[user] Goal 2".to_owned()),
        ];
        let out = prompt::elide_to_budget(&parts, 120);
        assert!(out.contains("[user] Goal 1"));
        assert!(out.contains("[user] Goal 2"));
        assert!(out.contains("elided for summary"));
    }

    #[test]
    fn rpc_dispatch_smoke() {
        let mut state = rpc::RpcState::new();
        let ver = rpc::dispatch_op(&mut state, "version", &json!({})).unwrap();
        assert_eq!(ver["crate"], "tofu-compaction");
        assert_eq!(ver["pure_rust"], true);

        let clamp = rpc::dispatch_op(
            &mut state,
            "budget_clamp_text",
            &json!({"tool_name": "read_files", "content": "hello world", "ceiling": 100}),
        )
        .unwrap();
        assert_eq!(clamp["changed"], false);
    }

    #[test]
    fn persist_splitters_and_helpers() {
        assert_eq!(
            persist::short_id("toolu_0123456789abcdef9999"),
            "456789abcdef9999"
        );
        assert_eq!(
            persist::sanitize_filename("hello/world:test!", 60),
            "hello_world_test"
        );
        assert_eq!(
            persist::first_meaningful_line("════════\n\nActual title\nBody"),
            "Actual title"
        );
    }

    #[test]
    fn budget_and_manual_core_helpers() {
        let mut demands = std::collections::HashMap::new();
        demands.insert("a".to_owned(), 1000);
        demands.insert("b".to_owned(), 1000);
        let minimums = std::collections::HashMap::new();
        let alloc = budget::allocate_round_allowances(&demands, &minimums, 1000);
        assert_eq!(alloc.get("a"), Some(&500));
        assert_eq!(alloc.get("b"), Some(&500));

        let clamped = budget::clamp_tool_result_text("run_command", &"line\n".repeat(500), 300);
        assert_eq!(clamped["changed"], true);
        assert!(clamped["content"]
            .as_str()
            .unwrap()
            .contains("chars elided"));

        let msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hello"}),
            json!({"role": "assistant", "content": "hi"}),
        ];
        assert_eq!(manual::system_end(&msgs), 1);
        assert!(manual::msgs_fingerprint(&msgs).contains("\"role\": \"system\""));
    }

    #[test]
    fn reactive_and_builtin_steps_smoke() {
        let msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "do it"}),
            json!({"role": "assistant", "reasoning_content": "a".repeat(200), "content": "ok"}),
            json!({"role": "assistant", "reasoning_content": "b".repeat(200), "content": "latest"}),
        ];
        let plan = builtin_steps::plan_strip_thinking(&msgs, 1, 0, true);
        assert_eq!(plan["indices"], json!([2]));

        let img_msgs = vec![
            json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}]}),
            json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,BBB"}}]}),
        ];
        let img_plan = reactive::plan_strip_images_aggressive(&img_msgs, 1);
        assert_eq!(img_plan["stripped"], 1);
    }

    #[test]
    fn budget_v2_and_policy_and_routing_and_pipeline_smoke() {
        let marker = budget_v2::select_recovery_marker(true, true, true, false);
        assert!(marker.contains("already shows the start"));
        assert_eq!(
            budget_v2::resume_cursor("tool-result:abc", "hello", marker, "hello world"),
            "5"
        );
        let ev_id = budget_v2::evidence_id_for_text("sample");
        assert!(ev_id.starts_with("ev_") && ev_id.len() == 27);

        assert!(summary_policy::proactive_economic_attempt(
            true, 10_000, 20_000
        ));
        assert!(!summary_policy::proactive_economic_attempt(
            true, 25_000, 20_000
        ));
        let (head, tail) =
            summary_policy::summary_input_split_user_cut("hello world again", 12).expect("split");
        assert!(head.starts_with("hello world "));
        assert!(tail.ends_with("again"));

        let init = routing_policy::init_summary_route(
            &json!({"model": "gpt-4o"}),
            &json!({}),
            Some(&json!(1000)),
            Some(&json!(500)),
            Some(&json!(500)),
            None,
        );
        assert_eq!(init["earlyReturn"], false);
        assert_eq!(init["policy"], "aa-cheapest");

        let decomp = pipeline_resume::admission_decompose_measurement(
            10_000,
            5_000,
            1_000,
            "tiktoken",
            4,
            "tofu.prompt-admission/v2",
        );
        assert_eq!(decomp["toolSchemaTokens"], 2_000);
        assert_eq!(decomp["messageTokens"], 8_000);

        let steps = pipeline_resume::layer1_default_steps(None, true, true);
        assert_eq!(steps.as_array().unwrap().len(), 5);
    }

    #[test]
    fn step_and_method_plans_emit_structured_logs() {
        let mut st = rpc::RpcState::new();
        let msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "q1"}),
            json!({"role": "assistant", "reasoning_content": "r".repeat(200), "content": "a".repeat(2500)}),
            json!({"role": "tool", "name": "read_files", "content": "File: a.py\n".to_owned() + &"x".repeat(3000)}),
            json!({"role": "tool", "name": "read_files", "content": "File: a.py\nlatest"}),
            json!({"role": "user", "content": "q2"}),
            json!({"role": "assistant", "reasoning_content": "r2", "content": "done"}),
        ];

        let st_plan = rpc::dispatch_op(
            &mut st,
            "step_plan_strip_thinking",
            &json!({"messages": msgs, "thinking_hot_tail": 1, "ignore_cache_prefix": true, "conv_id": "conv-1"}),
        )
        .unwrap();
        assert_eq!(st_plan["logLevel"], "info");
        assert!(st_plan["logMessage"]
            .as_str()
            .unwrap()
            .contains("[L1-think]"));

        let dedup = rpc::dispatch_op(
            &mut st,
            "methods_plan_latest_state_dedup",
            &json!({"messages": msgs, "micro_hot_tail": 1, "ignore_cache_prefix": true, "conv_id": "conv-1"}),
        )
        .unwrap();
        assert_eq!(dedup["logLevel"], "info");
        assert!(dedup["logMessage"].as_str().unwrap().contains("[M1-dedup]"));

        let oc_prune = rpc::dispatch_op(
            &mut st,
            "methods_plan_prune_opencode",
            &json!({"messages": msgs, "ignore_cache_prefix": true, "conv_id": "conv-1"}),
        )
        .unwrap();
        assert_eq!(oc_prune["logLevel"], "debug");
        assert!(oc_prune["logMessage"]
            .as_str()
            .unwrap()
            .contains("[OCprune]"));

        let drop_p = rpc::dispatch_op(
            &mut st,
            "methods_plan_drop_turns",
            &json!({"messages": msgs, "turns": [[1, 5]], "ignore_cache_prefix": true, "conv_id": "conv-1"}),
        )
        .unwrap();
        assert_eq!(drop_p["logLevel"], "info");
        assert!(drop_p["logMessage"].as_str().unwrap().contains("[Editor]"));
    }
}
