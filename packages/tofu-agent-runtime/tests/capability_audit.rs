use std::fs;
use std::path::Path;
use tofu_agent_runtime::acp::capabilities as acp_capabilities;
use tofu_agent_runtime::codex::capabilities as codex_capabilities;
use tofu_agent_runtime::contracts::{RuntimeCapabilities, CAPABILITY_NAMES};

type Evidence<'a> = (&'a str, &'a str, &'a str);

fn true_flags(capabilities: &RuntimeCapabilities) -> Vec<&'static str> {
    CAPABILITY_NAMES
        .iter()
        .copied()
        .filter(|name| capabilities.supports(name))
        .collect()
}

/// Every true flag must name a test *file and function that still exists*.
/// A deleted or renamed evidence test fails this audit instead of leaving a
/// stale string green.
fn assert_evidence(capabilities: &RuntimeCapabilities, evidence: &[Evidence<'_>]) {
    for flag in true_flags(capabilities) {
        let Some((_, file, function)) = evidence.iter().find(|(name, _, _)| *name == flag) else {
            panic!("capability {flag} is true without an evidence test");
        };
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        let source = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("evidence file {file} is unreadable: {error}"));
        let needle = format!("fn {function}(");
        assert!(
            source.contains(&needle),
            "capability {flag} names missing evidence test {file}::{function}"
        );
    }
    for (flag, _, _) in evidence {
        assert!(
            capabilities.supports(flag),
            "evidence names false capability {flag}"
        );
    }
}

#[test]
fn codex_capability_flags_are_backed_by_behavior() {
    let capabilities = codex_capabilities(true);
    assert_eq!(
        true_flags(&capabilities),
        vec![
            "supports_system_prompt",
            "supports_context_injection",
            "supports_native_resume",
            "supports_native_fork",
            "supports_native_compaction",
            "supports_steering",
            "supports_mcp",
            "supports_approvals",
            "supports_usage",
        ]
    );
    assert_evidence(
        &capabilities,
        &[
            (
                "supports_system_prompt",
                "tests/codex_adapter.rs",
                "codex_session_turn_usage_and_denied_approval",
            ),
            (
                "supports_context_injection",
                "tests/stdio_handoff.rs",
                "handoff_delivers_once_then_resume_sends_only_new_input",
            ),
            (
                "supports_native_resume",
                "tests/codex_adapter.rs",
                "codex_resume_rejects_missing_native_thread_before_resume",
            ),
            (
                "supports_native_fork",
                "tests/codex_adapter.rs",
                "codex_session_turn_usage_and_denied_approval",
            ),
            (
                "supports_native_compaction",
                "tests/codex_adapter.rs",
                "codex_session_turn_usage_and_denied_approval",
            ),
            (
                "supports_steering",
                "tests/stdio_steer.rs",
                "steering_reaches_a_running_codex_turn",
            ),
            (
                "supports_mcp",
                "tests/codex_adapter.rs",
                "codex_session_turn_usage_and_denied_approval",
            ),
            (
                "supports_approvals",
                "tests/stdio_approvals.rs",
                "stdio_service_forwards_and_allows_codex_command_approval",
            ),
            (
                "supports_usage",
                "tests/codex_adapter.rs",
                "codex_session_turn_usage_and_denied_approval",
            ),
        ],
    );
    assert!(!codex_capabilities(false).supports_mcp);
}

#[test]
fn antigravity_acp_capability_flags_are_backed_by_behavior() {
    let capabilities = acp_capabilities(true, true, false, true);
    assert_eq!(
        true_flags(&capabilities),
        vec![
            "supports_system_prompt",
            "supports_context_injection",
            "supports_native_resume",
            "supports_mcp",
            "supports_approvals",
        ]
    );
    assert_evidence(
        &capabilities,
        &[
            (
                "supports_system_prompt",
                "tests/acp_adapter.rs",
                "acp_probe_prompt_denial_and_resume",
            ),
            (
                "supports_context_injection",
                "tests/stdio_handoff.rs",
                "handoff_delivers_once_to_acp_prompt_then_resume_sends_only_new_input",
            ),
            (
                "supports_native_resume",
                "tests/acp_adapter.rs",
                "acp_probe_prompt_denial_and_resume",
            ),
            (
                "supports_mcp",
                "tests/acp_adapter.rs",
                "acp_probe_prompt_denial_and_resume",
            ),
            (
                "supports_approvals",
                "tests/stdio_approvals.rs",
                "stdio_service_selects_acp_allow_option",
            ),
        ],
    );
}

#[test]
fn opencode_capability_flags_do_not_claim_system_prompt_or_steering() {
    let capabilities = acp_capabilities(true, false, true, true);
    assert_eq!(
        true_flags(&capabilities),
        vec![
            "supports_context_injection",
            "supports_native_resume",
            "supports_native_fork",
            "supports_mcp",
            "supports_approvals",
        ]
    );
    assert_evidence(
        &capabilities,
        &[
            (
                "supports_context_injection",
                "tests/stdio_handoff.rs",
                "handoff_delivers_once_to_acp_prompt_then_resume_sends_only_new_input",
            ),
            (
                "supports_native_resume",
                "tests/opencode_adapter.rs",
                "opencode_config_options_models_and_session_operations",
            ),
            (
                "supports_native_fork",
                "tests/opencode_adapter.rs",
                "opencode_config_options_models_and_session_operations",
            ),
            (
                "supports_mcp",
                "tests/acp_adapter.rs",
                "acp_probe_prompt_denial_and_resume",
            ),
            (
                "supports_approvals",
                "tests/acp_adapter.rs",
                "acp_probe_prompt_denial_and_resume",
            ),
        ],
    );
    assert!(!capabilities.supports_system_prompt);
    assert!(!capabilities.supports_steering);
    assert!(!capabilities.supports_usage);
}
