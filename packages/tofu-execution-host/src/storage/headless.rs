//! Headless client tools use the resident Session with the task-result store.
//! There is no saved-conversation or built-in-tool authority in these ports.

use super::*;

impl NativeEnginePortsFactory {
    pub(super) fn headless_ports(&self, task: &StartRequest) -> Result<EnginePorts, HostError> {
        use tofu_core_rs::engine::storage_v2::HeadlessTaskStore;
        use tofu_core_rs::engine::tools::ClientOnlyToolPort;

        let Some(client) = &self.config.storage_client else {
            return Err(HostError::LaunchFailed {
                detail: "Headless tasks require configured storage.".into(),
            });
        };
        let checkpoint = &task.context["headlessCheckpoint"];
        let version = checkpoint["version"].as_u64().unwrap_or(0);
        let store = HeadlessTaskStore::new(
            Arc::clone(client),
            task.identity.owner_user_id,
            &task.identity.task_id,
            checkpoint["record"].clone(),
            version,
        )
        .map_err(|error| HostError::LaunchFailed {
            detail: error.message,
        })?;

        let mut routed = task.clone();
        let specs = routed.context["provider"]["tools"]
            .as_array_mut()
            .ok_or_else(|| HostError::InvalidRequest {
                field: "tools",
                detail: "Expected a client tool array.".into(),
            })?;
        let tools = ClientOnlyToolPort::new(
            Arc::clone(&self.command_registry),
            task.identity.owner_user_id,
            &task.identity.task_id,
            specs,
        )
        .map_err(|detail| HostError::InvalidRequest {
            field: "tools",
            detail,
        })?;
        Ok(EnginePorts {
            provider: self.provider(&routed)?,
            tools: Arc::new(tools),
            store: Arc::new(store),
            redactor: self.redactor(),
        })
    }
}
