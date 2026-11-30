//! Context projection and handoff records for external runtimes.
//!
//! The composer remains the only owner of *what* context exists. This module
//! only projects an already composed result onto a runtime's declared
//! abilities. Full history is never replayed into an external native session;
//! that would pollute native history, waste tokens and invalidate its cache.

use crate::contracts::{ContextAuthority, RuntimeCapabilities};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedContext {
    #[serde(default)]
    pub messages: Vec<Value>,
    #[serde(default)]
    pub manifest: Vec<Value>,
    #[serde(default)]
    pub estimated_tokens: u64,
    #[serde(default)]
    pub covered_turn_ids: Vec<String>,
}

impl PreparedContext {
    pub fn system_text(&self) -> String {
        self.messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
            .filter_map(|message| message.get("content").map(content_text))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub fn latest_user_text(&self) -> String {
        self.messages
            .iter()
            .rev()
            .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
            .and_then(|message| message.get("content"))
            .map(content_text)
            .unwrap_or_default()
    }
}

fn content_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    parts
        .iter()
        .filter_map(|part| {
            if let Some(text) = part.as_str() {
                return Some(text.to_string());
            }
            if part.get("type").and_then(Value::as_str) == Some("text") {
                return part.get("text").and_then(Value::as_str).map(str::to_string);
            }
            None
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffSummary {
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub completed: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub open_items: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub covered_turn_ids: Vec<String>,
}

pub fn render_handoff(summary: &HandoffSummary, max_chars: Option<usize>) -> String {
    let mut text = String::new();
    let mut push_section = |title: &str, rows: &[String]| {
        let rows = rows
            .iter()
            .map(|row| row.trim())
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>();
        if rows.is_empty() {
            return;
        }
        text.push_str("## ");
        text.push_str(title);
        text.push('\n');
        for row in rows {
            text.push_str("- ");
            text.push_str(row);
            text.push('\n');
        }
        text.push('\n');
    };
    if !summary.objective.trim().is_empty() {
        push_section("Objective", &[summary.objective.trim().to_string()]);
    }
    push_section("Completed", &summary.completed);
    push_section("Constraints", &summary.constraints);
    push_section("Open items", &summary.open_items);
    push_section("Evidence", &summary.evidence);
    let text = text.trim_end().to_string();
    match max_chars {
        Some(limit) if text.chars().count() > limit => {
            let truncated: String = text.chars().take(limit).collect();
            format!("{}\n[handoff truncated]", truncated.trim_end())
        }
        _ => text,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeContextProjection {
    pub system_prompt: String,
    pub initial_text: String,
    pub authority: String,
    #[serde(default)]
    pub omitted_messages: u64,
    #[serde(default)]
    pub estimated_tokens: u64,
    #[serde(default)]
    pub delivered_blocks: Vec<String>,
    #[serde(default)]
    pub withheld: Vec<String>,
    #[serde(default)]
    pub digest: String,
}

pub fn project_context(
    prepared: &PreparedContext,
    capabilities: &RuntimeCapabilities,
    handoff: Option<&HandoffSummary>,
    system_prompt: &str,
    max_chars: Option<usize>,
) -> RuntimeContextProjection {
    let mut withheld = Vec::new();
    let mut delivered = Vec::new();
    let mut system_parts = Vec::new();
    if !system_prompt.trim().is_empty() {
        if capabilities.supports_system_prompt {
            system_parts.push(system_prompt.trim().to_string());
            delivered.push("explicit_system_prompt".to_string());
        } else {
            withheld.push("system_prompt".to_string());
        }
    }
    let composed_system = prepared.system_text();
    if !composed_system.is_empty() {
        if capabilities.supports_system_prompt {
            system_parts.push(composed_system);
            delivered.push("composed_system".to_string());
        } else {
            withheld.push("composed_system".to_string());
        }
    }
    let mut initial_text = String::new();
    if !capabilities.supports_context_injection {
        withheld.push("context_injection".to_string());
    } else if let Some(handoff) = handoff {
        initial_text = render_handoff(handoff, max_chars);
        if !initial_text.is_empty() {
            delivered.push("handoff".to_string());
        }
    }
    let omitted_messages = if capabilities.context_authority == ContextAuthority::External {
        if !prepared.messages.is_empty() {
            withheld.push("full_history".to_string());
        }
        prepared.messages.len() as u64
    } else {
        initial_text = prepared
            .messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) != Some("system"))
            .filter_map(|message| message.get("content").map(content_text))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        delivered.push("composed_messages".to_string());
        0
    };
    let digest = projection_digest(
        &system_parts.join("\n\n"),
        &initial_text,
        capabilities.context_authority,
        &delivered,
        handoff
            .map(|row| row.covered_turn_ids.as_slice())
            .unwrap_or(&[]),
    );
    RuntimeContextProjection {
        system_prompt: system_parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        initial_text,
        authority: match capabilities.context_authority {
            ContextAuthority::Tofu => "tofu",
            ContextAuthority::External => "external",
        }
        .to_string(),
        omitted_messages,
        estimated_tokens: prepared.estimated_tokens,
        delivered_blocks: delivered,
        withheld,
        digest,
    }
}

fn projection_digest(
    system: &str,
    initial: &str,
    authority: ContextAuthority,
    delivered: &[String],
    covered_turn_ids: &[String],
) -> String {
    canonical_digest(&serde_json::json!({
        "system": system,
        "initial": initial,
        "authority": authority,
        "delivered": delivered,
        "covered_turn_ids": covered_turn_ids,
    }))
}

pub fn canonical_digest(value: &Value) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextHandoffRecord {
    pub handoff_id: String,
    pub conversation_id: String,
    pub runtime_instance_id: String,
    pub external_session_id: String,
    pub generation: u64,
    #[serde(default)]
    pub covered_turn_ids: Vec<String>,
    pub delivered_context_digest: String,
    pub created_at: f64,
}

impl ContextHandoffRecord {
    pub fn verify(&self) -> Result<(), String> {
        let expected = handoff_id(
            &self.conversation_id,
            &self.runtime_instance_id,
            &self.external_session_id,
            self.generation,
            &self.covered_turn_ids,
            &self.delivered_context_digest,
        );
        if self.handoff_id != expected {
            return Err("handoff_id does not match its content".to_string());
        }
        Ok(())
    }
}

pub fn handoff_id(
    conversation_id: &str,
    runtime_instance_id: &str,
    external_session_id: &str,
    generation: u64,
    covered_turn_ids: &[String],
    delivered_context_digest: &str,
) -> String {
    canonical_digest(&serde_json::json!({
        "conversation_id": conversation_id,
        "runtime_instance_id": runtime_instance_id,
        "external_session_id": external_session_id,
        "generation": generation,
        "covered_turn_ids": covered_turn_ids,
        "delivered_context_digest": delivered_context_digest,
    }))
}

pub fn build_handoff_record(
    conversation_id: &str,
    session: &crate::contracts::RuntimeSession,
    projection: &RuntimeContextProjection,
    created_at: f64,
) -> ContextHandoffRecord {
    let covered_turn_ids: Vec<String> = Vec::new();
    let id = handoff_id(
        conversation_id,
        &session.runtime_instance_id,
        &session.external_session_id,
        session.generation,
        &covered_turn_ids,
        &projection.digest,
    );
    ContextHandoffRecord {
        handoff_id: id,
        conversation_id: conversation_id.to_string(),
        runtime_instance_id: session.runtime_instance_id.clone(),
        external_session_id: session.external_session_id.clone(),
        generation: session.generation,
        covered_turn_ids,
        delivered_context_digest: projection.digest.clone(),
        created_at,
    }
}
