//! Production bindings of engine ports to the storage.v2 client
//! (`packages/tofu-storage-client`, Phase 3a).
//!
//! Responsibility: settle tool output through the SAME known-credential
//! redactor the storage client applies at write time
//! (`CredentialRedactor::current(owner)`, including the owner's
//! model-routing keys through `ModelRoutingKnownSecrets`), so settlement and
//! storage never disagree about what is a credential. No second redactor
//! exists in the engine.
//!
//! `StorageV2DurableStore` uses that same client for every durable operation.
//! The host supplies the existing Turn projection owner and scheduled-Turn
//! dispatcher; this adapter does not invent a second projection or queue policy.

mod binding;
mod headless;
pub(crate) use binding::{
    active_human_steers, commit_human_guidance_answer, human_steer_record,
    start_attempt_with_project_grant,
};
pub use binding::{
    claim_horizon, claim_next_worker_job, complete_worker_job, coordination_owner_source,
    create_successor_attempt, dispatch_attempt_worker, heartbeat_worker_job,
    list_compaction_archives, read_all_task_events, read_attempt, read_checkpoint_archive,
    read_resume_source_plan, read_turn_record, resolve_owner_request_source,
    retire_attempt_interrupted, retire_attempt_interrupted_with_options, start_attempt,
    verify_worker_claim_state, CheckpointArchive, PreparedTurnEvent, SteerRequeue, StorageIdentity,
    StorageProjection, StorageV2DurableStore, WorkerClaim,
};
pub use headless::{
    is_scoped_headless_tool_task_id, owns_sqlite_headless_tool_record,
    owns_tofudb_headless_tool_record, paid_headless_round_id, HeadlessTaskStore,
    PaidHeadlessProtocol, PaidHeadlessRoute, PAID_CONTEXT,
};

use std::sync::Arc;

use serde_json::Value;
use tofu_storage_client::CredentialRedactor;

use super::redaction::SettlementRedactor;

pub(crate) fn worker_cancellation_requested(job_or_claim: &Value) -> bool {
    job_or_claim["cancelRequestedAtMs"]
        .as_u64()
        .is_some_and(|at| at > 0)
}

/// `SettlementRedactor` over the storage client's credential redactor.
pub struct StorageCredentialRedactor(pub Arc<CredentialRedactor>);

impl SettlementRedactor for StorageCredentialRedactor {
    fn redact_value(&self, owner_user_id: u64, v: &Value) -> Value {
        self.0.current(Some(owner_user_id)).redact_value(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tofu_storage_client::{CredentialFiles, OwnerCredentialSource};

    struct OwnerKeys;

    impl OwnerCredentialSource for OwnerKeys {
        fn owner_credential_keys(&self, owner: u64) -> Result<Vec<(String, String)>, String> {
            Ok(if owner == 7 {
                vec![("route-a".into(), "owner-route-key-0123456789".into())]
            } else {
                Vec::new()
            })
        }
    }

    /// Recent fix "credential redaction at write time and at tool
    /// settlement": settlement uses the storage client's redactor, so an
    /// owner's model-routing key is redacted for that owner only.
    #[test]
    fn settlement_redacts_the_owners_model_routing_keys_with_the_storage_redactor() {
        let config =
            std::env::temp_dir().join(format!("tofu-engine-redaction-{}", std::process::id()));
        std::fs::create_dir_all(&config).unwrap();
        let redactor = StorageCredentialRedactor(Arc::new(CredentialRedactor::new(
            CredentialFiles::in_config_dir(&config),
            Arc::new(OwnerKeys),
        )));
        let output = json!({"text": "key=owner-route-key-0123456789"});
        let mine = redactor.redact_value(7, &output);
        let other = redactor.redact_value(8, &output);
        std::fs::remove_dir_all(&config).ok();
        assert!(!mine.to_string().contains("owner-route-key-0123456789"));
        assert!(other.to_string().contains("owner-route-key-0123456789"));
    }
}
