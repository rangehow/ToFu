//! `tofu-server`'s concrete resident-execution port.
//!
//! One [`NativeExecutionHost`] is shared by both boundaries:
//! - [`ExecutionPort`], which answers the composition gate and the internal
//!   submit path;
//! - [`TaskExecutionPort`], which serves `POST /api/v4/tasks/start` and
//!   `POST /api/v4/tasks/{id}/abort`.
//!
//! Supported start bodies use `kind: "native-turn"` (with explicit resolved
//! Turn identity/input) as well as standalone deliverable kinds
//! (`"longform-report"`, `"slides-deck"`, `"research"`, and
//! `"research-action"`). Unknown or retired task kinds are refused with a typed
//! `execution_operation_unsupported`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::execution_host::engine::{ActiveTurnRegistry, PendingHumanGateRegistry};
use crate::execution_host::{HostError, NativeExecutionHost};
use http::StatusCode;
use sha2::Digest as _;
use tofu_core_rs::engine::oauth::{OAuthTokenManager, RustlsOAuthRefreshTransport};
use tofu_core_rs::engine::provider_routing::SecretKeySource;
use tofu_core_rs::engine::provider_wire::{ProviderCircuitBreaker, StreamingTransportPort};
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::execution::TaskExecutionFailure;

use tofu_mcp::network::native::NativeNetworkBinding;

#[cfg(test)]
use crate::execution::{ExecutionPort, ExecutionRequest};
#[cfg(test)]
use crate::execution_host::engine::ControlEndpoint;
#[cfg(test)]
use crate::execution_host::ExecutionHostPort;
#[cfg(test)]
use http::Method;
#[cfg(test)]
use serde_json::{json, Value};
#[cfg(test)]
use std::time::SystemTime;
#[cfg(test)]
use tofu_front_host::routes::execution::TaskExecutionPort;

mod codex_oauth;
mod execution_port;
#[cfg(all(test, unix))]
mod headless_test;
mod headless_text;
mod mcp_and_workers;
mod paper_build;
mod personal_timer;
mod resident_control;
pub(crate) mod start_request;
mod task_abort_snapshot;
mod task_control;
mod task_port;
#[cfg(test)]
mod tests;
#[cfg(all(test, unix))]
mod tests_deliverables_and_swarm;
#[cfg(all(test, unix))]
mod tests_resident_and_paper;

/// Native owner shared by the composition gate and the task routes.
pub struct NativeExecution {
    pub(super) host: Arc<NativeExecutionHost>,
    pub(super) commands: Option<Arc<ActiveTurnRegistry>>,
    pub(super) human_gates: Option<Arc<PendingHumanGateRegistry>>,
    pub(super) push_hub: Option<Arc<PushHub>>,
    pub(super) resident_control: Option<PathBuf>,
    pub(super) compaction_storage: Option<(Arc<tofu_storage_client::StorageV2Client>, PathBuf)>,
    pub(super) compaction_network: Mutex<Option<Arc<NativeNetworkBinding>>>,
    pub(super) circuit_breaker: Arc<ProviderCircuitBreaker>,
    pub(super) oauth_factory: Option<Arc<crate::execution_host::NativeEnginePortsFactory>>,
    pub(super) oauth_manager: Mutex<Option<Arc<OAuthTokenManager>>>,
}

impl NativeExecution {
    pub fn new(host: Arc<NativeExecutionHost>) -> Self {
        Self {
            host,
            commands: None,
            human_gates: None,
            push_hub: None,
            resident_control: None,
            compaction_storage: None,
            compaction_network: Mutex::new(None),
            circuit_breaker: ProviderCircuitBreaker::new(3, std::time::Duration::from_secs(30)),
            oauth_factory: None,
            oauth_manager: Mutex::new(None),
        }
    }

    pub(crate) fn with_circuit_breaker(
        mut self,
        circuit_breaker: Arc<ProviderCircuitBreaker>,
    ) -> Self {
        self.circuit_breaker = circuit_breaker;
        self
    }

    pub(crate) fn with_oauth_factory(
        mut self,
        factory: Arc<crate::execution_host::NativeEnginePortsFactory>,
    ) -> Self {
        self.oauth_factory = Some(factory);
        self
    }

    pub(crate) fn circuit_breaker(&self) -> Arc<ProviderCircuitBreaker> {
        Arc::clone(&self.circuit_breaker)
    }

    pub(crate) fn oauth_manager(&self) -> Option<Arc<OAuthTokenManager>> {
        let (storage, config_dir) = self.compaction_storage.as_ref()?;
        if let Some(factory) = &self.oauth_factory {
            if let Some(shared) = factory.oauth_manager_for_owner(storage.owner_id()) {
                return Some(shared);
            }
        }
        let mut guard = self
            .oauth_manager
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if guard.is_none() {
            *guard = Some(OAuthTokenManager::new(
                Arc::new(Arc::clone(storage)),
                Arc::new(RustlsOAuthRefreshTransport {
                    web_config: Default::default(),
                }),
                SecretKeySource::ConfigDir(config_dir.clone()),
            ));
        }
        guard.clone()
    }

    pub(crate) fn with_command_registry(mut self, commands: Arc<ActiveTurnRegistry>) -> Self {
        self.commands = Some(commands);
        self
    }

    pub(crate) fn with_human_gates(mut self, human_gates: Arc<PendingHumanGateRegistry>) -> Self {
        self.human_gates = Some(human_gates);
        self
    }

    pub(crate) fn with_push_hub(mut self, push_hub: Arc<PushHub>) -> Self {
        self.push_hub = Some(push_hub);
        self
    }

    pub(crate) fn with_compaction_storage(
        mut self,
        storage: Option<Arc<tofu_storage_client::StorageV2Client>>,
        config_dir: PathBuf,
    ) -> Self {
        self.compaction_storage = storage.map(|storage| (storage, config_dir));
        self
    }

    pub(crate) fn compaction_transport(&self) -> Option<Arc<dyn StreamingTransportPort>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(Arc::new(
            self.outbound_network()?
                .provider_transport(runtime, Some("subscription".into())),
        ))
    }

    pub(super) fn outbound_network(&self) -> Option<Arc<NativeNetworkBinding>> {
        let (storage, config_dir) = self.compaction_storage.as_ref()?;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let mut binding = self.compaction_network.lock().ok()?;
        if binding.is_none() {
            *binding = NativeNetworkBinding::for_process(
                storage.owner_id(),
                config_dir.clone(),
                runtime.clone(),
                None,
            )
            .ok();
        }
        binding.clone()
    }

    pub(crate) fn with_resident_control(mut self, path: PathBuf) -> Self {
        self.resident_control = Some(path);
        self
    }

    pub fn host(&self) -> &Arc<NativeExecutionHost> {
        &self.host
    }

    pub(super) fn failure(error: HostError) -> TaskExecutionFailure {
        TaskExecutionFailure::from_status(
            error.status_code(),
            error.code(),
            error.title(),
            error.detail(),
        )
    }

    pub(super) fn unsupported(operation: &str, detail: &str) -> TaskExecutionFailure {
        TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            format!("`{operation}` is not implemented by the native execution owner: {detail}"),
        )
    }
}

pub(super) fn invalid(field: &str, detail: &str) -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Invalid execution request",
        format!("`{field}`: {detail}"),
    )
}
