//! Machine-readable harness registry (`rootless_vm/harness_profiles.py`).

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{opt_str, py_repr_str, req_str};

#[derive(Debug, Clone, Copy)]
pub struct HarnessProfileDef {
    pub profile_id: &'static str,
    pub harbor_agent: &'static str,
    pub agent_name: &'static str,
    pub agent_version: Option<&'static str>,
    pub credential_boundary: &'static str,
    pub trajectory_format: &'static str,
    pub comparison_target: Option<&'static str>,
    pub default_max_output_tokens: Option<i64>,
    pub default_context_window_tokens: Option<i64>,
    pub default_max_rounds: Option<i64>,
    pub default_context_checkpoint_tokens: Option<i64>,
    pub host_dispatch: bool,
    pub notes: &'static str,
}

impl HarnessProfileDef {
    pub fn requires_guest_credentials(&self) -> bool {
        self.credential_boundary == "guest-explicit"
    }

    pub fn to_json(&self) -> Value {
        json!({
            "profile_id": self.profile_id,
            "harbor_agent": self.harbor_agent,
            "agent_name": self.agent_name,
            "agent_version": self.agent_version,
            "credential_boundary": self.credential_boundary,
            "trajectory_format": self.trajectory_format,
            "comparison_target": self.comparison_target,
            "default_max_output_tokens": self.default_max_output_tokens,
            "default_context_window_tokens": self.default_context_window_tokens,
            "default_max_rounds": self.default_max_rounds,
            "default_context_checkpoint_tokens": self.default_context_checkpoint_tokens,
            "host_dispatch": self.host_dispatch,
            "notes": self.notes,
        })
    }
}

pub const PROFILES: &[HarnessProfileDef] = &[
    HarnessProfileDef {
        profile_id: "claude-code",
        harbor_agent: "claude-code",
        agent_name: "claude-code",
        agent_version: None,
        credential_boundary: "guest-explicit",
        trajectory_format: "ATIF-v1.7",
        comparison_target: Some("Harbor Claude Code installed agent"),
        default_max_output_tokens: None,
        default_context_window_tokens: None,
        default_max_rounds: None,
        default_context_checkpoint_tokens: None,
        host_dispatch: false,
        notes: "Harbor installs and runs Claude Code inside the task container; use only with explicitly authorized short-lived guest credentials.",
    },
    HarnessProfileDef {
        profile_id: "codex",
        harbor_agent: "codex",
        agent_name: "codex",
        agent_version: None,
        credential_boundary: "guest-explicit",
        trajectory_format: "ATIF-v1.7",
        comparison_target: Some("Harbor Codex installed agent"),
        default_max_output_tokens: None,
        default_context_window_tokens: None,
        default_max_rounds: None,
        default_context_checkpoint_tokens: None,
        host_dispatch: false,
        notes: "Harbor installs and runs Codex CLI inside the task container; use only with explicitly authorized short-lived guest credentials.",
    },
    HarnessProfileDef {
        profile_id: "codex-kimi",
        harbor_agent: "rootless_vm.harbor_codex_kimi_agent:CodexKimiGuestAgent",
        agent_name: "codex-kimi-guest",
        agent_version: Some("0.149.1"),
        credential_boundary: "host-only",
        trajectory_format: "ATIF-v1.7",
        comparison_target: Some("Codex CLI 0.149.1 over the same Meituan kimi-k3"),
        default_max_output_tokens: None,
        default_context_window_tokens: Some(272_000),
        default_max_rounds: None,
        default_context_checkpoint_tokens: Some(244_800),
        host_dispatch: false,
        notes: "Pinned Codex runs in the disposable guest; the Kimi credential stays inside the formal launcher's loopback-only Responses→Chat proxy.",
    },
    HarnessProfileDef {
        profile_id: "deepseek-minimal",
        harbor_agent: "rootless_vm.harbor_deepseek_minimal_agent:DeepSeekMinimalHostAgent",
        agent_name: "deepseek-minimal-host",
        agent_version: Some("1.0.2"),
        credential_boundary: "host-only",
        trajectory_format: "ATIF-v1.7",
        comparison_target: Some("DeepSeek Harness Minimal"),
        default_max_output_tokens: Some(256_000),
        default_context_window_tokens: Some(393_216),
        default_max_rounds: Some(4_096),
        default_context_checkpoint_tokens: None,
        host_dispatch: true,
        notes: "Official Minimal prompt and bash/str_replace_editor surface over the host-side physically pinned model dispatcher.",
    },
    HarnessProfileDef {
        profile_id: "mini-swe-agent",
        harbor_agent: "mini-swe-agent",
        agent_name: "mini-swe-agent",
        agent_version: None,
        credential_boundary: "guest-explicit",
        trajectory_format: "ATIF-v1.7",
        comparison_target: Some("Upstream mini-SWE-agent; DeepSWE reference harness"),
        default_max_output_tokens: None,
        default_context_window_tokens: None,
        default_max_rounds: None,
        default_context_checkpoint_tokens: None,
        host_dispatch: false,
        notes: "Installed agent version must be pinned for a measured run; use explicit short-lived guest credentials and a verified Docker/cloud backend. Pier leaderboard parity is not implied.",
    },
    HarnessProfileDef {
        profile_id: "opencode",
        harbor_agent: "rootless_vm.harbor_opencode_agent:OpenCodeGuestAgent",
        agent_name: "opencode-guest",
        agent_version: Some("1.19.0"),
        credential_boundary: "host-only",
        trajectory_format: "ATIF-v1.7",
        comparison_target: Some("Pinned OpenCode through a host-only model proxy"),
        default_max_output_tokens: Some(32_768),
        default_context_window_tokens: Some(200_000),
        default_max_rounds: None,
        default_context_checkpoint_tokens: None,
        host_dispatch: false,
        notes: "Requires the audited evaluations.swebench launcher for proxy and binary provenance.",
    },
    HarnessProfileDef {
        profile_id: "tofu",
        harbor_agent: "rootless_vm.harbor_tofu_agent:TofuHostAgent",
        agent_name: "tofu-host",
        agent_version: Some("0.8.4"),
        credential_boundary: "host-only",
        trajectory_format: "ATIF-v1.7",
        comparison_target: None,
        default_max_output_tokens: Some(32_768),
        default_context_window_tokens: None,
        default_max_rounds: Some(4_096),
        default_context_checkpoint_tokens: Some(300_000),
        host_dispatch: true,
        notes: "Tofu recovery/checkpoint harness; optimized for robust completion.",
    },
    HarnessProfileDef {
        profile_id: "tofu-kimi",
        harbor_agent: "rootless_vm.harbor_tofu_runtime_agent:TofuKimiRuntimeAgent",
        agent_name: "tofu-kimi-runtime",
        agent_version: Some("0.17.0"),
        credential_boundary: "host-only",
        trajectory_format: "ATIF-v1.7",
        comparison_target: Some("Production Tofu AgentRuntime over the same Meituan kimi-k3"),
        default_max_output_tokens: None,
        default_context_window_tokens: Some(272_000),
        default_max_rounds: None,
        default_context_checkpoint_tokens: None,
        host_dispatch: true,
        notes: "Formal candidate path: production AgentRuntime owns model/context/orchestration; only exclusive client tools cross into rootless QEMU.",
    },
];

pub fn lookup_profile(profile_id: &str) -> OpsResult<&'static HarnessProfileDef> {
    if let Some(p) = PROFILES.iter().find(|p| p.profile_id == profile_id) {
        return Ok(p);
    }
    let choices = PROFILES
        .iter()
        .map(|p| p.profile_id)
        .collect::<Vec<_>>()
        .join(", ");
    Err(OpsError::value_error(format!(
        "unknown harness {}; choose one of: {choices}",
        py_repr_str(profile_id)
    )))
}

pub fn op_harness_profile(payload: &Value) -> OpsResult<Value> {
    let profile_id = req_str(payload, "profile_id")?;
    Ok(lookup_profile(profile_id)?.to_json())
}

pub fn op_harness_profile_ids(_payload: &Value) -> OpsResult<Value> {
    let ids: Vec<&str> = PROFILES.iter().map(|p| p.profile_id).collect();
    Ok(json!(ids))
}

pub fn op_harness_profiles(_payload: &Value) -> OpsResult<Value> {
    let list: Vec<Value> = PROFILES.iter().map(|p| p.to_json()).collect();
    Ok(json!(list))
}

pub fn op_profile_for_agent(payload: &Value) -> OpsResult<Value> {
    let Some(agent) = opt_str(payload, "agent") else {
        return Ok(Value::Null);
    };
    if agent.is_empty() {
        return Ok(Value::Null);
    }
    for profile in PROFILES {
        if agent == profile.harbor_agent || agent == profile.agent_name {
            return Ok(profile.to_json());
        }
    }
    Ok(Value::Null)
}
