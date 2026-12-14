use serde_json::{json, Value};
use tofu_agent_runtime::context::{
    build_handoff_record, project_context, HandoffSummary, PreparedContext,
};
use tofu_agent_runtime::contracts::{
    ContextAuthority, RuntimeCapabilities, RuntimeError, RuntimeSession, RuntimeUsage, TurnStatus,
};
use tofu_agent_runtime::routing::{require_runtime_for_purpose, ExecutionPurpose};
use tofu_agent_runtime::session::{MemorySessionStore, RuntimeSessionBinding, RuntimeSessionStore};

fn capabilities() -> RuntimeCapabilities {
    RuntimeCapabilities {
        context_authority: ContextAuthority::External,
        supports_system_prompt: true,
        supports_context_injection: true,
        supports_native_resume: true,
        supports_native_compaction: true,
        supports_usage: true,
        protocol_version: "fixture-v1".to_string(),
        evidence: vec!["fixture".to_string()],
        ..RuntimeCapabilities {
            context_authority: ContextAuthority::External,
            supports_model_round: false,
            supports_system_prompt: false,
            supports_context_injection: false,
            supports_native_resume: false,
            supports_native_fork: false,
            supports_native_compaction: false,
            supports_steering: false,
            supports_mcp: false,
            supports_approvals: false,
            supports_usage: false,
            supports_background_execution: false,
            protocol_version: String::new(),
            evidence: Vec::new(),
        }
    }
}

fn prepared() -> PreparedContext {
    PreparedContext {
        messages: vec![
            json!({"role": "system", "content": "stable policy"}),
            json!({"role": "user", "content": "old request"}),
            json!({"role": "assistant", "content": "old answer"}),
            json!({"role": "user", "content": "current request"}),
        ],
        manifest: vec![json!({"id": "policy", "source": "platform"})],
        estimated_tokens: 12,
        covered_turn_ids: vec!["t1".to_string(), "t2".to_string()],
    }
}

#[test]
fn capabilities_round_trip_and_model_round_gate() {
    let caps = capabilities();
    let encoded = serde_json::to_value(&caps).unwrap();
    let decoded: RuntimeCapabilities = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, caps);
    assert_eq!(
        require_runtime_for_purpose(&caps, ExecutionPurpose::ModelRound),
        Err(RuntimeError::unsupported("supports_model_round"))
    );
    assert_eq!(
        require_runtime_for_purpose(&caps, ExecutionPurpose::SupportTask),
        Err(RuntimeError::unsupported("supports_model_round"))
    );
    assert_eq!(
        require_runtime_for_purpose(&caps, ExecutionPurpose::MultiAgentWorker),
        Err(RuntimeError::unsupported("supports_background_execution"))
    );
    assert_eq!(
        require_runtime_for_purpose(&caps, ExecutionPurpose::AgentTurn),
        Ok(())
    );
    assert_eq!(caps.require("supports_native_resume"), Ok(()));
    assert_eq!(
        caps.require("supports_native_fork"),
        Err(RuntimeError::unsupported("supports_native_fork"))
    );
    let bg_caps = RuntimeCapabilities {
        supports_background_execution: true,
        ..caps.clone()
    };
    assert_eq!(
        require_runtime_for_purpose(&bg_caps, ExecutionPurpose::MultiAgentWorker),
        Ok(())
    );
    let model_caps = RuntimeCapabilities {
        supports_model_round: true,
        ..caps
    };
    assert_eq!(
        require_runtime_for_purpose(&model_caps, ExecutionPurpose::ModelRound),
        Ok(())
    );
    assert_eq!(
        require_runtime_for_purpose(&model_caps, ExecutionPurpose::SupportTask),
        Ok(())
    );
    assert_eq!(
        require_runtime_for_purpose(&model_caps, ExecutionPurpose::MultiAgentWorker),
        Ok(())
    );
}

#[test]
fn external_projection_sends_one_handoff_without_replaying_history() {
    let caps = capabilities();
    let summary = HandoffSummary {
        objective: "finish the migration".to_string(),
        completed: vec!["schema drafted".to_string()],
        constraints: vec!["no provider token copying".to_string()],
        open_items: vec!["run regression".to_string()],
        covered_turn_ids: vec!["t1".to_string(), "t2".to_string()],
        ..HandoffSummary::default()
    };
    let first = project_context(&prepared(), &caps, Some(&summary), "operator policy", None);
    assert_eq!(first.authority, "external");
    assert!(first.system_prompt.contains("stable policy"));
    assert!(first.system_prompt.contains("operator policy"));
    assert!(first.initial_text.contains("finish the migration"));
    assert_eq!(first.omitted_messages, 4);
    assert!(first.withheld.contains(&"full_history".to_string()));
    assert!(first.delivered_blocks.contains(&"handoff".to_string()));

    let resumed = project_context(&prepared(), &caps, None, "", None);
    assert!(resumed.initial_text.is_empty());
    assert_eq!(resumed.omitted_messages, 4);
    assert_eq!(
        project_context(&prepared(), &caps, None, "", None).digest,
        resumed.digest
    );
}

#[test]
fn projection_respects_missing_system_and_injection_support() {
    let caps = RuntimeCapabilities {
        supports_system_prompt: false,
        supports_context_injection: false,
        ..capabilities()
    };
    let summary = HandoffSummary {
        objective: "x".to_string(),
        ..HandoffSummary::default()
    };
    let projection = project_context(&prepared(), &caps, Some(&summary), "policy", None);
    assert!(projection.system_prompt.is_empty());
    assert!(projection.initial_text.is_empty());
    for withheld in ["system_prompt", "composed_system", "context_injection"] {
        assert!(projection.withheld.contains(&withheld.to_string()));
    }
}

#[test]
fn handoff_record_is_content_addressed_and_tamper_visible() {
    let session = RuntimeSession {
        runtime_instance_id: "runtime-a".to_string(),
        external_session_id: "thread-1".to_string(),
        conversation_id: "conv-1".to_string(),
        environment_id: "local".to_string(),
        workspace_id: String::new(),
        generation: 1,
        metadata: Default::default(),
    };
    let projection = project_context(
        &PreparedContext::default(),
        &capabilities(),
        Some(&HandoffSummary {
            objective: "work".to_string(),
            ..HandoffSummary::default()
        }),
        "",
        None,
    );
    let record = build_handoff_record("conv-1", &session, &projection, 10.0);
    assert_eq!(record.verify(), Ok(()));
    let mut tampered = record.clone();
    tampered.covered_turn_ids = vec!["tampered".to_string()];
    assert_eq!(
        tampered.verify(),
        Err("handoff_id does not match its content".to_string())
    );
    let encoded = serde_json::to_value(&record).unwrap();
    let decoded: tofu_agent_runtime::context::ContextHandoffRecord =
        serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, record);
}

#[test]
fn session_binding_codec_and_owner_scope() {
    let store = MemorySessionStore::default();
    let session = RuntimeSession {
        runtime_instance_id: "runtime-a".to_string(),
        external_session_id: "thread-1".to_string(),
        conversation_id: "conv-1".to_string(),
        environment_id: "local".to_string(),
        workspace_id: String::new(),
        generation: 1,
        metadata: Default::default(),
    };
    let binding = RuntimeSessionBinding::from_session("conv-1", "7", &session, "").unwrap();
    store.put(binding.clone());
    assert_eq!(store.get("7", "conv-1", "runtime-a"), Some(binding.clone()));
    assert_eq!(store.get("8", "conv-1", "runtime-a"), None);
    let committed = binding.committed("turn-1", "digest", None, 1.0);
    assert_eq!(committed.last_committed_turn_id, "turn-1");
    let failed = committed.committed("", "digest-2", None, 2.0);
    assert_eq!(failed.last_committed_turn_id, "turn-1");
    assert_eq!(failed.delivered_context_digest, "digest-2");
    let encoded = serde_json::to_value(&committed).unwrap();
    let decoded: RuntimeSessionBinding = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, committed);
}

#[test]
fn usage_never_invents_unknown_values() {
    let usage = RuntimeUsage::default();
    assert!(!usage.is_known());
    let encoded = serde_json::to_value(&usage).unwrap();
    let object: &Value = &encoded;
    assert!(object.get("input_tokens").is_none());
    let usage = RuntimeUsage {
        input_tokens: Some(1),
        output_tokens: Some(2),
        total_tokens: Some(3),
        source: "fixture".to_string(),
        ..RuntimeUsage::default()
    };
    assert!(usage.is_known());
    for (status, expected_wire) in [
        (TurnStatus::Completed, "\"completed\""),
        (TurnStatus::Failed, "\"failed\""),
        (TurnStatus::Interrupted, "\"interrupted\""),
        (TurnStatus::Cancelled, "\"cancelled\""),
    ] {
        let wire = serde_json::to_string(&status).unwrap();
        assert_eq!(wire, expected_wire);
        let decoded: TurnStatus = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded, status);
    }
}
