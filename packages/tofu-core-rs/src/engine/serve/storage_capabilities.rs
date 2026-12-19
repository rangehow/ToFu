//! Owner-scoped storage capability resolution for resident jobs.
//!
//! `tofu-engine serve` used to probe `client.health(None)` once at boot and pin
//! every Coordinator, device-wait and durable-job gate from that single JSON
//! document. When the authority was still starting, a transient transport
//! failure produced `probe_error: database_unavailable` (or a not-ready health
//! payload) without capability fields, so those gates stayed false for the
//! life of the process even after the authority became ready.
//!
//! Every owner-scoped gate now resolves through the single declarative
//! capability contract (`StorageCapabilities::has_owner_scoped_capability`)
//! over one shared `StorageCapabilityAuthority`. The boot probe is only an
//! initial cache entry. A completed ready probe is authoritative — including a
//! ready payload that omits a capability, which stays fail-closed for a
//! genuinely unsupported authority — while an unavailable or not-ready probe
//! is refreshed on demand instead of pinning a boot-time negative. No timeout,
//! sleep, or retry knob is added: `StorageV2Client::health` owns its existing
//! probe deadline and the supervisor cadence remains the retry loop.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use tofu_storage_client::{StorageCapabilities, StorageV2Client};

use super::automation;
use super::orchestration_text_role;
use tofu_contracts::conversation_dispatch::{CONVERSATION_JOB_KIND, PLANNER_JOB_KIND};

/// One resolved view of every owner-scoped authority capability the resident
/// job gates and advertised durable job kinds consume.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct StorageCapabilitySnapshot {
    pub(super) research_harvest: bool,
    pub(super) native_swarm: bool,
    pub(super) automation_execution: bool,
    pub(super) coordinator_report: bool,
    pub(super) coordinator_board: bool,
    pub(super) coordinator_deadline: bool,
    pub(super) coordinator_deadline_recovery: bool,
    pub(super) coordinator_report_files: bool,
    pub(super) device_wait: bool,
    pub(super) device_wait_selector: bool,
    pub(super) router_report_notice: bool,
    pub(super) orchestration_role_execution: bool,
    pub(super) orchestration_role_chain: bool,
    pub(super) orchestration_first_edge_branch: bool,
    pub(super) orchestration_checklist_role: bool,
    pub(super) orchestration_first_edge_checklist: bool,
    pub(super) project_integration: bool,
    pub(super) assignment_publication: bool,
}

impl StorageCapabilitySnapshot {
    /// Evaluate every owner-scoped capability from one health payload through
    /// the declarative capability contract (never raw JSON field comparisons).
    pub(super) fn resolve(capabilities: StorageCapabilities, health: &Value) -> Self {
        let has = |field: &str| capabilities.has_owner_scoped_capability(health, field);
        Self {
            research_harvest: has("ownerScopedWorkerClaims"),
            native_swarm: has(tofu_contracts::swarm_native_dispatch::SQLITE_CAPABILITY),
            automation_execution: has(automation::CAPABILITY),
            coordinator_report: has(tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY),
            coordinator_board: has(tofu_contracts::coordinator_board::CAPABILITY),
            coordinator_deadline: has(tofu_contracts::coordinator_deadline::CAPABILITY),
            coordinator_deadline_recovery: has(
                tofu_contracts::coordinator_deadline::RECOVERY_CAPABILITY,
            ),
            coordinator_report_files: has(tofu_contracts::coordinator_report::FILES_CAPABILITY),
            device_wait: has("ownerScopedDesktopConnectionObservation"),
            device_wait_selector: has("ownerScopedDesktopDeviceWaitSelector"),
            router_report_notice: has(tofu_contracts::router_report_notice::CAPABILITY),
            orchestration_role_execution: has("ownerScopedOrchestrationRoleExecution"),
            orchestration_role_chain: has("ownerScopedOrchestrationRoleChain"),
            orchestration_first_edge_branch: has("ownerScopedOrchestrationFirstEdgeBranch"),
            orchestration_checklist_role: has("ownerScopedOrchestrationChecklistRole"),
            orchestration_first_edge_checklist: has("ownerScopedOrchestrationFirstEdgeChecklist"),
            project_integration: has("ownerScopedProjectIntegration"),
            assignment_publication: has("ownerScopedAssignmentPublication"),
        }
    }

    /// Durable worker job kinds admitted by the current capability snapshot.
    pub(super) fn durable_job_kinds(&self, trading_replay_available: bool) -> Vec<&'static str> {
        let mut kinds = vec![CONVERSATION_JOB_KIND, PLANNER_JOB_KIND];
        if trading_replay_available {
            kinds.push(tofu_storage_client::trading_replay_job::kind());
        }
        if self.native_swarm {
            kinds.push(tofu_contracts::swarm_native_dispatch::WORKER_JOB_KIND);
        }
        if self.automation_execution {
            kinds.extend([
                automation::CLOCK_KIND,
                automation::EVENT_KIND,
                automation::RUN_KIND,
            ]);
        }
        if self.research_harvest {
            kinds.push(tofu_contracts::research_review_dispatch::JOB_KIND);
            kinds.push(tofu_contracts::research_discovery_birth::HARVEST_JOB);
            kinds.push(tofu_contracts::research_survey_map::JOB_KIND);
            kinds.push(tofu_contracts::research_survey_map::MAP_BATCH_JOB);
            kinds.push(tofu_contracts::research_survey_map::REDUCE_JOB);
            kinds.push(tofu_contracts::research_survey_map::REDUCE_GROUP_JOB);
            kinds.push(tofu_contracts::research_survey_map::SYNTHESIS_JOB);
            kinds.push(tofu_contracts::research_survey_map::MULTI_SYNTHESIS_JOB);
            kinds.push(tofu_contracts::research_discovery_birth::SEARCH_JOB);
            kinds.push(tofu_contracts::research_document::JOB_KIND);
            kinds.push(tofu_contracts::research_ideate::JOB_KIND);
        }
        if self.project_integration {
            kinds.push(tofu_contracts::integration_execution::JOB_KIND);
        }
        if self.assignment_publication {
            kinds.push(tofu_contracts::assignment_publication::JOB_KIND);
        }
        if self.router_report_notice {
            kinds.push(tofu_contracts::router_report_notice::JOB_KIND);
        }
        if self.coordinator_deadline {
            kinds.push(tofu_contracts::coordinator_deadline::JOB_KIND);
        }
        if self.orchestration_role_execution {
            kinds.push(orchestration_text_role::KIND);
        }
        if self.orchestration_role_chain {
            kinds.push(orchestration_text_role::CHAIN_KIND);
            if self.orchestration_first_edge_branch {
                kinds.push(orchestration_text_role::FIRST_EDGE_KIND);
            }
            if self.orchestration_checklist_role {
                kinds.push(orchestration_text_role::CHECKLIST_KIND);
            }
            if self.orchestration_first_edge_checklist {
                kinds.push(orchestration_text_role::FIRST_EDGE_CHECKLIST_KIND);
            }
        }
        kinds
    }
}

fn probe_complete(health: &Value) -> bool {
    health.get("probe_error").is_none() && health.get("ready") == Some(&Value::Bool(true))
}

/// Shared capability resolver over one authority client.
pub(super) struct StorageCapabilityAuthority {
    capabilities: StorageCapabilities,
    probe: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    health: Mutex<Value>,
}

impl StorageCapabilityAuthority {
    /// Probe the authority once and keep that payload as the initial cache
    /// entry; unready/unavailable entries are refreshed by `snapshot`.
    pub(super) fn from_client(client: Arc<StorageV2Client>) -> Self {
        let capabilities = client.capabilities();
        let probe: Arc<dyn Fn() -> Value + Send + Sync> = Arc::new(move || {
            if capabilities.supports_health_probe {
                client.health(None)
            } else {
                Value::Null
            }
        });
        let initial = probe();
        Self {
            capabilities,
            probe: Some(probe),
            health: Mutex::new(initial),
        }
    }

    #[cfg(test)]
    pub(super) fn fixed(capabilities: StorageCapabilities, health: Value) -> Self {
        Self {
            capabilities,
            probe: None,
            health: Mutex::new(health),
        }
    }

    pub(super) fn snapshot(&self) -> StorageCapabilitySnapshot {
        let health = self.current_health();
        StorageCapabilitySnapshot::resolve(self.capabilities, &health)
    }

    fn current_health(&self) -> Value {
        let mut cached = self.health.lock().unwrap_or_else(|p| p.into_inner());
        if probe_complete(&cached) {
            return cached.clone();
        }
        let Some(probe) = &self.probe else {
            return cached.clone();
        };
        // Hold the lock across the probe so concurrent Turns share one refresh
        // instead of issuing duplicate health RPCs during a cold start.
        let fresh = probe();
        if probe_complete(&fresh) {
            *cached = fresh.clone();
        }
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tofu_storage_client::StorageBackend;

    fn authority_with_probe(
        backend: StorageBackend,
        boot_health: Value,
        ready_health: Value,
    ) -> (
        StorageCapabilityAuthority,
        Arc<AtomicUsize>,
        Arc<Mutex<bool>>,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let probe_calls = Arc::clone(&calls);
        let state = Arc::new(Mutex::new(false));
        let state_for_probe = Arc::clone(&state);
        let boot_for_probe = boot_health.clone();
        let probe: Arc<dyn Fn() -> Value + Send + Sync> = Arc::new(move || {
            probe_calls.fetch_add(1, Ordering::SeqCst);
            let ready = *state_for_probe.lock().unwrap_or_else(|p| p.into_inner());
            if ready {
                ready_health.clone()
            } else {
                boot_for_probe.clone()
            }
        });
        let health = Mutex::new(boot_health);
        let authority = StorageCapabilityAuthority {
            capabilities: backend.capabilities(),
            probe: Some(probe),
            health,
        };
        (authority, calls, state)
    }

    #[test]
    fn coordinator_board_and_device_capabilities_refresh_after_boot_probe_is_unavailable() {
        let boot = json!({"ready": false, "probe_error": "database_unavailable"});
        let ready = json!({
            "ready": true,
            tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY: 1,
            tofu_contracts::coordinator_report::FILES_CAPABILITY: 1,
            tofu_contracts::coordinator_board::CAPABILITY: 1,
            tofu_contracts::coordinator_deadline::CAPABILITY: 1,
            "ownerScopedDesktopConnectionObservation": 1,
            "ownerScopedDesktopDeviceWaitSelector": 1,
        });
        let (authority, calls, state) = authority_with_probe(StorageBackend::Sqlite, boot, ready);

        let before = authority.snapshot();
        assert!(!before.coordinator_report);
        assert!(!before.coordinator_board);
        assert!(!before.coordinator_report_files);
        assert!(!before.device_wait);
        assert!(!before.device_wait_selector);

        // The authority becomes ready without an engine restart.
        *state.lock().unwrap() = true;
        let after = authority.snapshot();
        assert!(after.coordinator_report);
        assert!(after.coordinator_board);
        assert!(after.coordinator_report_files);
        assert!(after.coordinator_deadline);
        assert!(after.device_wait);
        assert!(after.device_wait_selector);

        // A ready probe is cached: no further RPCs.
        let probes = calls.load(Ordering::SeqCst);
        let _ = authority.snapshot();
        assert_eq!(calls.load(Ordering::SeqCst), probes);
    }

    #[test]
    fn capabilities_lacking_at_boot_become_available_once_authority_reports_ready() {
        let boot = json!({"ready": false});
        let ready = json!({
            "ready": true,
            tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY: 1,
            tofu_contracts::coordinator_board::CAPABILITY: 1,
        });
        let (authority, _, state) = authority_with_probe(StorageBackend::Postgres, boot, ready);
        let before = authority.snapshot();
        assert!(!before.coordinator_report);
        assert!(!before.coordinator_board);

        *state.lock().unwrap() = true;
        let after = authority.snapshot();
        assert!(after.coordinator_report);
        assert!(after.coordinator_board);
    }

    #[test]
    fn unsupported_ready_backend_stays_fail_closed() {
        let ready_without = json!({"ready": true, "backend": "sqlite", "protocol": "storage.v1"});
        let authority =
            StorageCapabilityAuthority::fixed(StorageBackend::Sqlite.capabilities(), ready_without);
        let snapshot = authority.snapshot();
        assert!(!snapshot.coordinator_report);
        assert!(!snapshot.coordinator_board);
        assert!(!snapshot.coordinator_report_files);
        assert!(!snapshot.coordinator_deadline);
        assert!(!snapshot.device_wait);
        assert!(!snapshot.device_wait_selector);
    }

    #[test]
    fn implicit_capability_backend_reports_owner_scoped_capabilities_without_a_probe() {
        let authority = StorageCapabilityAuthority::fixed(
            StorageBackend::TofuDb.capabilities(),
            json!({"ready": false, "probe_error": "database_unavailable"}),
        );
        let snapshot = authority.snapshot();
        assert!(snapshot.coordinator_report);
        assert!(snapshot.coordinator_board);
        assert!(snapshot.coordinator_report_files);
        assert!(snapshot.device_wait);
    }
}
