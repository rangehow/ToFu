//! Session bindings between one ToFu conversation and one native runtime session.
//!
//! A binding is a mapping, not a second conversation authority. The full
//! conversation remains in its existing store; this record only lets a resumed
//! turn address the same native session and prevents re-delivering context.

use crate::context::ContextHandoffRecord;
use crate::contracts::{RuntimeError, RuntimeSession};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSessionBinding {
    pub conversation_id: String,
    pub owner_id: String,
    pub runtime_instance_id: String,
    pub external_session_id: String,
    #[serde(default = "default_environment")]
    pub environment_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default = "default_generation")]
    pub generation: u64,
    #[serde(default)]
    pub last_committed_turn_id: String,
    #[serde(default)]
    pub delivered_context_digest: String,
    #[serde(default)]
    pub handoff_record_id: String,
    #[serde(default)]
    pub updated_at: f64,
}

fn default_environment() -> String {
    "local".to_string()
}

fn default_generation() -> u64 {
    1
}

impl RuntimeSessionBinding {
    pub fn from_session(
        conversation_id: &str,
        owner_id: &str,
        session: &RuntimeSession,
        workspace_id: &str,
    ) -> Result<Self, RuntimeError> {
        session.validate()?;
        if conversation_id.trim().is_empty() || owner_id.trim().is_empty() {
            return Err(RuntimeError::invalid(
                "conversation_id and owner_id are required",
            ));
        }
        Ok(Self {
            conversation_id: conversation_id.to_string(),
            owner_id: owner_id.to_string(),
            runtime_instance_id: session.runtime_instance_id.clone(),
            external_session_id: session.external_session_id.clone(),
            environment_id: session.environment_id.clone(),
            workspace_id: if workspace_id.is_empty() {
                session.workspace_id.clone()
            } else {
                workspace_id.to_string()
            },
            generation: session.generation,
            last_committed_turn_id: String::new(),
            delivered_context_digest: String::new(),
            handoff_record_id: String::new(),
            updated_at: 0.0,
        })
    }

    pub fn committed(
        &self,
        turn_id: &str,
        delivered_context_digest: &str,
        handoff_record: Option<&ContextHandoffRecord>,
        updated_at: f64,
    ) -> Self {
        let mut next = self.clone();
        if !turn_id.is_empty() {
            next.last_committed_turn_id = turn_id.to_string();
        }
        next.delivered_context_digest = delivered_context_digest.to_string();
        if let Some(record) = handoff_record {
            next.handoff_record_id = record.handoff_id.clone();
        }
        next.updated_at = updated_at;
        next
    }

    pub fn validate(&self) -> Result<(), RuntimeError> {
        for (name, value) in [
            ("conversation_id", self.conversation_id.as_str()),
            ("owner_id", self.owner_id.as_str()),
            ("runtime_instance_id", self.runtime_instance_id.as_str()),
            ("external_session_id", self.external_session_id.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(RuntimeError::invalid(&format!("{name} is required")));
            }
        }
        if self.generation == 0 {
            return Err(RuntimeError::invalid("generation must be positive"));
        }
        Ok(())
    }
}

pub trait RuntimeSessionStore {
    fn get(
        &self,
        owner_id: &str,
        conversation_id: &str,
        runtime_instance_id: &str,
    ) -> Option<RuntimeSessionBinding>;
    fn put(&self, binding: RuntimeSessionBinding);
    fn delete(&self, owner_id: &str, conversation_id: &str, runtime_instance_id: &str);
}

/// Process-local store for one runtime owner. Durable persistence stays with the
/// conversation owner; this is not a storage authority.
#[derive(Default)]
pub struct MemorySessionStore {
    rows: Mutex<BTreeMap<String, RuntimeSessionBinding>>,
}

fn key(owner_id: &str, conversation_id: &str, runtime_instance_id: &str) -> String {
    format!("{owner_id}\u{1f}{conversation_id}\u{1f}{runtime_instance_id}")
}

impl RuntimeSessionStore for MemorySessionStore {
    fn get(
        &self,
        owner_id: &str,
        conversation_id: &str,
        runtime_instance_id: &str,
    ) -> Option<RuntimeSessionBinding> {
        self.rows.lock().ok().and_then(|rows| {
            rows.get(&key(owner_id, conversation_id, runtime_instance_id))
                .cloned()
        })
    }

    fn put(&self, binding: RuntimeSessionBinding) {
        if let Ok(mut rows) = self.rows.lock() {
            rows.insert(
                key(
                    &binding.owner_id,
                    &binding.conversation_id,
                    &binding.runtime_instance_id,
                ),
                binding,
            );
        }
    }

    fn delete(&self, owner_id: &str, conversation_id: &str, runtime_instance_id: &str) {
        if let Ok(mut rows) = self.rows.lock() {
            rows.remove(&key(owner_id, conversation_id, runtime_instance_id));
        }
    }
}
