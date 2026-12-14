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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{build_handoff_record, project_context, HandoffSummary, PreparedContext};
    use crate::contracts::{ContextAuthority, RuntimeCapabilities};

    fn sample_session() -> RuntimeSession {
        RuntimeSession {
            runtime_instance_id: "rt-1".to_string(),
            external_session_id: "ext-1".to_string(),
            conversation_id: "conv-1".to_string(),
            environment_id: "local".to_string(),
            workspace_id: "/ws/default".to_string(),
            generation: 2,
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn from_session_validates_session_and_required_identifiers() {
        let mut bad_session = sample_session();
        bad_session.external_session_id = "  ".to_string();
        assert_eq!(
            RuntimeSessionBinding::from_session("conv-1", "owner-1", &bad_session, ""),
            Err(RuntimeError::invalid("external_session_id is required"))
        );

        let mut zero_gen = sample_session();
        zero_gen.generation = 0;
        assert_eq!(
            RuntimeSessionBinding::from_session("conv-1", "owner-1", &zero_gen, ""),
            Err(RuntimeError::invalid("generation must be positive"))
        );

        let valid = sample_session();
        assert_eq!(
            RuntimeSessionBinding::from_session("  ", "owner-1", &valid, ""),
            Err(RuntimeError::invalid(
                "conversation_id and owner_id are required"
            ))
        );
        assert_eq!(
            RuntimeSessionBinding::from_session("conv-1", "\t", &valid, ""),
            Err(RuntimeError::invalid(
                "conversation_id and owner_id are required"
            ))
        );

        // Empty workspace_id falls back to session.workspace_id; explicit workspace_id overrides it.
        let inherited =
            RuntimeSessionBinding::from_session("conv-1", "owner-1", &valid, "").unwrap();
        assert_eq!(inherited.workspace_id, "/ws/default");
        assert_eq!(inherited.generation, 2);
        assert_eq!(inherited.environment_id, "local");
        assert!(inherited.last_committed_turn_id.is_empty());
        assert!(inherited.delivered_context_digest.is_empty());
        assert!(inherited.handoff_record_id.is_empty());
        assert_eq!(inherited.updated_at, 0.0);

        let overridden =
            RuntimeSessionBinding::from_session("conv-1", "owner-1", &valid, "/ws/override")
                .unwrap();
        assert_eq!(overridden.workspace_id, "/ws/override");
    }

    #[test]
    fn committed_updates_turn_digest_and_handoff_record_id_selectively() {
        let session = sample_session();
        let binding =
            RuntimeSessionBinding::from_session("conv-1", "owner-1", &session, "").unwrap();
        let caps = RuntimeCapabilities {
            context_authority: ContextAuthority::External,
            supports_model_round: false,
            supports_system_prompt: true,
            supports_context_injection: true,
            supports_native_resume: true,
            supports_native_fork: false,
            supports_native_compaction: false,
            supports_steering: false,
            supports_mcp: false,
            supports_approvals: false,
            supports_usage: false,
            supports_background_execution: false,
            protocol_version: "v1".to_string(),
            evidence: Vec::new(),
        };
        let proj = project_context(
            &PreparedContext::default(),
            &caps,
            Some(&HandoffSummary {
                objective: "ship".to_string(),
                ..HandoffSummary::default()
            }),
            "",
            None,
        );
        let handoff = build_handoff_record("conv-1", &session, &proj, 100.0);

        let first = binding.committed("turn-1", "digest-1", Some(&handoff), 12.5);
        assert_eq!(first.last_committed_turn_id, "turn-1");
        assert_eq!(first.delivered_context_digest, "digest-1");
        assert_eq!(first.handoff_record_id, handoff.handoff_id);
        assert_eq!(first.updated_at, 12.5);

        // Empty turn_id and None handoff preserve the previously committed turn & handoff_id.
        let second = first.committed("", "digest-2", None, 25.0);
        assert_eq!(second.last_committed_turn_id, "turn-1");
        assert_eq!(second.delivered_context_digest, "digest-2");
        assert_eq!(second.handoff_record_id, handoff.handoff_id);
        assert_eq!(second.updated_at, 25.0);

        // New non-empty turn_id advances last_committed_turn_id.
        let third = second.committed("turn-2", "digest-3", None, 30.0);
        assert_eq!(third.last_committed_turn_id, "turn-2");
        assert_eq!(third.delivered_context_digest, "digest-3");
        assert_eq!(third.handoff_record_id, handoff.handoff_id);
    }

    #[test]
    fn memory_session_store_put_overwrite_delete_and_isolates_scopes() {
        let store = MemorySessionStore::default();
        let session = sample_session();
        let b1 = RuntimeSessionBinding::from_session("conv-1", "owner-a", &session, "").unwrap();
        let b2 = RuntimeSessionBinding::from_session("conv-1", "owner-b", &session, "").unwrap();
        let b3 = RuntimeSessionBinding::from_session("conv-2", "owner-a", &session, "").unwrap();

        store.put(b1.clone());
        store.put(b2.clone());
        store.put(b3.clone());

        assert_eq!(store.get("owner-a", "conv-1", "rt-1"), Some(b1.clone()));
        assert_eq!(store.get("owner-b", "conv-1", "rt-1"), Some(b2.clone()));
        assert_eq!(store.get("owner-a", "conv-2", "rt-1"), Some(b3.clone()));
        assert_eq!(store.get("owner-a", "conv-1", "rt-2"), None);

        // Overwrite updates only the matching composite key.
        let updated = b1.committed("turn-9", "dig-9", None, 99.0);
        store.put(updated.clone());
        assert_eq!(store.get("owner-a", "conv-1", "rt-1"), Some(updated));
        assert_eq!(store.get("owner-b", "conv-1", "rt-1"), Some(b2.clone()));

        // Deleting one scope leaves sibling owners and conversations untouched.
        store.delete("owner-a", "conv-1", "rt-1");
        assert_eq!(store.get("owner-a", "conv-1", "rt-1"), None);
        assert_eq!(store.get("owner-b", "conv-1", "rt-1"), Some(b2));
        assert_eq!(store.get("owner-a", "conv-2", "rt-1"), Some(b3));
    }
}
