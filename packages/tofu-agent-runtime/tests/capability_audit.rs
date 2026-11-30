use tofu_agent_runtime::acp::capabilities as acp_capabilities;
use tofu_agent_runtime::codex::capabilities as codex_capabilities;
use tofu_agent_runtime::contracts::{RuntimeCapabilities, CAPABILITY_NAMES};

fn true_flags(capabilities: &RuntimeCapabilities) -> Vec<&'static str> {
    CAPABILITY_NAMES
        .iter()
        .copied()
        .filter(|name| capabilities.supports(name))
        .collect()
}

fn assert_evidence(capabilities: &RuntimeCapabilities, evidence: &[(&str, &str)]) {
    for flag in true_flags(capabilities) {
        assert!(
            evidence.iter().any(|(name, _)| *name == flag),
            "capability {flag} is true without an adapter behavior/test in the audit table"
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
                "tests/codex_adapter.rs developerInstructions",
            ),
            (
                "supports_context_injection",
                "tests/stdio_handoff.rs codex handoff",
            ),
            (
                "supports_native_resume",
                "tests/codex_adapter.rs thread/read before resume",
            ),
            ("supports_native_fork", "tests/codex_adapter.rs thread/fork"),
            (
                "supports_native_compaction",
                "tests/codex_adapter.rs thread/compact/start",
            ),
            (
                "supports_steering",
                "tests/stdio_steer.rs concurrent turn/steer",
            ),
            ("supports_mcp", "tests/codex_adapter.rs config.mcp_servers"),
            (
                "supports_approvals",
                "tests/stdio_approvals.rs codex approval",
            ),
            ("supports_usage", "tests/codex_adapter.rs tokenUsage"),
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
                "tests/acp_adapter.rs _meta.antigravity.systemPrompt",
            ),
            (
                "supports_context_injection",
                "tests/stdio_handoff.rs ACP handoff",
            ),
            (
                "supports_native_resume",
                "tests/acp_adapter.rs session/resume",
            ),
            (
                "supports_mcp",
                "tests/acp_adapter.rs session/new mcpServers",
            ),
            (
                "supports_approvals",
                "tests/stdio_approvals.rs session/request_permission",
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
                "tests/stdio_handoff.rs ACP handoff",
            ),
            (
                "supports_native_resume",
                "tests/opencode_adapter.rs session/resume",
            ),
            (
                "supports_native_fork",
                "tests/opencode_adapter.rs session/fork",
            ),
            (
                "supports_mcp",
                "tests/acp_adapter.rs session/new mcpServers",
            ),
            (
                "supports_approvals",
                "tests/acp_adapter.rs session/request_permission",
            ),
        ],
    );
    assert!(!capabilities.supports_system_prompt);
    assert!(!capabilities.supports_steering);
    assert!(!capabilities.supports_usage);
}
