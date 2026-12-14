//! First-party context compaction engine: anchoring, evidence/continuity,
//! L2 transforms, summaries and receipts.

#![forbid(unsafe_code)]

pub mod anchor;
pub mod common;
pub mod context_ledger;
pub mod continuity;
pub mod evidence;
pub mod handoff;
pub mod history;
pub mod layer2_helpers;
pub mod manual;
pub mod methods;
pub mod orchestration_helpers;
pub mod pipeline_resume;
pub mod prompt;
pub mod receipt;
pub mod summary_cost;
pub mod summary_evidence;
pub mod summary_failure;
pub mod summary_policy;
pub mod tokens;
pub mod wave2_compact;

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
        // Dense-run boundaries of the single-pass scanner: length >= 40 and
        // distinct >= 16 over the `[A-Za-z0-9+/=]` class, matching the
        // retired regex `[A-Za-z0-9+/=]{40,}` semantics exactly.
        let fifteen_distinct: String = "abcdefghijklmno".repeat(3)[..40].to_string();
        assert_eq!(common::cheap_estimate_text(&fifteen_distinct), 40 / 3 + 1);
        let sixteen_distinct: String = "abcdefghijklmnop".repeat(3)[..40].to_string();
        assert_eq!(common::cheap_estimate_text(&sixteen_distinct), 40);
        let thirty_nine = &dense[..39];
        assert_eq!(common::cheap_estimate_text(thirty_nine), 39 / 3 + 1);
        assert_eq!(
            common::cheap_estimate_text(&format!("hello {dense}")),
            64 + (6 / 3 + 1)
        );
        assert_eq!(
            common::cheap_estimate_text(&format!("{sixteen_distinct}界{sixteen_distinct}")),
            81
        );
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
    fn manual_core_helpers() {
        let msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hello"}),
            json!({"role": "assistant", "content": "hi"}),
        ];
        assert_eq!(manual::system_end(&msgs), 1);
        assert!(manual::msgs_fingerprint(&msgs).contains("\"role\": \"system\""));
    }

    #[test]
    fn summary_policy_and_pipeline_gating_and_step_ordering() {
        // Proactive economic attempt: requires proactive=true AND strictly below usable.
        assert!(summary_policy::proactive_economic_attempt(
            true, 10_000, 20_000
        ));
        assert!(!summary_policy::proactive_economic_attempt(
            true, 20_000, 20_000
        ));
        assert!(!summary_policy::proactive_economic_attempt(
            true, 25_000, 20_000
        ));
        assert!(!summary_policy::proactive_economic_attempt(
            false, 10_000, 20_000
        ));

        // User-cut splitting: zero low_chars refuses; whitespace cut attaches exact pass markers;
        // unbroken tokens fall back to exact char boundary without panicking on UTF-8.
        assert_eq!(
            summary_policy::summary_input_split_user_cut("hello", 0),
            None
        );
        let (head, tail) =
            summary_policy::summary_input_split_user_cut("hello world again", 12).expect("split");
        assert_eq!(
            head,
            format!("hello world {}", summary_policy::PASS_CONTINUES)
        );
        assert_eq!(tail, format!("{}again", summary_policy::PASS_CONTINUED));
        let (cjk_head, cjk_tail) =
            summary_policy::summary_input_split_user_cut("你好世界测试", 3).expect("cjk split");
        assert_eq!(
            cjk_head,
            format!("你好世{}", summary_policy::PASS_CONTINUES)
        );
        assert_eq!(
            cjk_tail,
            format!("{}界测试", summary_policy::PASS_CONTINUED)
        );

        // Admission measurement decomposition: proportional scaling + sum conservation + clamping.
        let decomp = pipeline_resume::admission_decompose_measurement(
            10_000,
            5_000,
            1_000,
            "tiktoken",
            4,
            "tofu.prompt-admission/v2",
        );
        assert_eq!(decomp["measurementVersion"], "tofu.prompt-admission/v2");
        assert_eq!(decomp["toolSchemaTokens"], 2_000);
        assert_eq!(decomp["messageTokens"], 8_000);
        assert_eq!(decomp["totalTokens"], 10_000);
        assert_eq!(decomp["method"], "tiktoken");
        assert_eq!(decomp["messageCount"], 4);
        assert_eq!(decomp["_toolSchemaLocalTokens"], 1_000);
        // Zero local_total clamps schema into [0, prompt_tokens] and empty method falls back to "unknown".
        let clamped = pipeline_resume::admission_decompose_measurement(500, 0, 900, "", 1, "v2");
        assert_eq!(clamped["toolSchemaTokens"], 500);
        assert_eq!(clamped["messageTokens"], 0);
        assert_eq!(clamped["method"], "unknown");
        // Negative prompt_tokens clamps to 0 with zero components.
        let neg = pipeline_resume::admission_decompose_measurement(-42, 100, 50, "est", 0, "v2");
        assert_eq!(neg["totalTokens"], 0);
        assert_eq!(neg["toolSchemaTokens"], 0);
        assert_eq!(neg["messageTokens"], 0);

        // Layer-1 default step ordering across all optional-stage toggles and explicit overrides.
        assert_eq!(
            pipeline_resume::layer1_default_steps(None, false, false),
            json!([
                "strip_thinking",
                "compact_tool_results",
                "strip_cold_images"
            ])
        );
        assert_eq!(
            pipeline_resume::layer1_default_steps(None, true, false),
            json!([
                "strip_thinking",
                "compact_tool_results",
                "fold_paired_interstitial",
                "strip_cold_images"
            ])
        );
        assert_eq!(
            pipeline_resume::layer1_default_steps(None, false, true),
            json!([
                "strip_thinking",
                "compact_tool_results",
                "strip_cold_images",
                "compact_cold_assistant"
            ])
        );
        assert_eq!(
            pipeline_resume::layer1_default_steps(None, true, true),
            json!([
                "strip_thinking",
                "compact_tool_results",
                "fold_paired_interstitial",
                "strip_cold_images",
                "compact_cold_assistant"
            ])
        );
        // Explicit Null falls back to defaults; explicit array overrides verbatim.
        assert_eq!(
            pipeline_resume::layer1_default_steps(Some(&serde_json::Value::Null), false, false),
            json!([
                "strip_thinking",
                "compact_tool_results",
                "strip_cold_images"
            ])
        );
        let custom = json!(["compact_tool_results"]);
        assert_eq!(
            pipeline_resume::layer1_default_steps(Some(&custom), true, true),
            custom
        );

        // Post-summary admission failure modes: physical fit deferral vs credential/error/reduction refusals.
        let fit_decision = json!({
            "contextWindowTokens": 200_000,
            "resolvedOutputTokens": 16_000,
            "windowSafetyTokens": 180_000
        });
        let deferred = pipeline_resume::admission_post_summary_decision(
            false,
            "summary_provider_unavailable",
            false,
            150_000,
            140_000,
            10_000,
            160_000,
            Some(&fit_decision),
        );
        assert_eq!(deferred["outcome"], "defer_physical_fit");
        assert_eq!(deferred["action"], "defer_compaction_physical_fit");
        assert_eq!(deferred["contextLimit"], 200_000);
        assert_eq!(deferred["roundMaxTokens"], 16_000);

        let creds = pipeline_resume::admission_post_summary_decision(
            false,
            "summary_credentials_unavailable",
            true,
            190_000,
            180_000,
            10_000,
            160_000,
            Some(&fit_decision),
        );
        assert_eq!(creds["outcome"], "refuse_credentials");
        assert_eq!(creds["action"], "refuse_summary_credentials");
        assert!(creds["message"]
            .as_str()
            .unwrap()
            .contains("No main-provider request was sent"));

        let comp_err = pipeline_resume::admission_post_summary_decision(
            false,
            "summary_rate_limited",
            false,
            190_000,
            180_000,
            10_000,
            160_000,
            Some(&fit_decision),
        );
        assert_eq!(comp_err["outcome"], "refuse_compaction_error");
        assert_eq!(comp_err["reason"], "summary_rate_limited");
        assert!(comp_err["message"]
            .as_str()
            .unwrap()
            .contains("summary_rate_limited"));

        let insuf = pipeline_resume::admission_post_summary_decision(
            true,
            "",
            false,
            170_000,
            160_000,
            10_000,
            160_000,
            Some(&fit_decision),
        );
        assert_eq!(insuf["outcome"], "refuse_summary_failed");
        assert_eq!(insuf["reason"], "insufficient_reduction");
        assert!(insuf["message"]
            .as_str()
            .unwrap()
            .contains("170,000 > 160,000"));
    }
}
