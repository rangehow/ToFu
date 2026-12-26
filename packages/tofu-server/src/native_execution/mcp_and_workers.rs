use crate::execution_host::engine::{CommandControlClient, ControlEndpoint};
use crate::execution_host::HostError;
use http::StatusCode;
use serde_json::{json, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::execution::McpToolInventory;
use tofu_front_host::routes::execution::{
    DurableJobAvailability, DurableOrchestrationRole, TaskExecutionFailure,
};

use super::*;

impl NativeExecution {
    pub(super) fn mcp_storage_scope(&self, principal: &AuthContext) -> Option<(u64, Option<u64>)> {
        let owner = u64::try_from(principal.owner_user_id?)
            .ok()
            .filter(|owner| *owner > 0)?;
        let (storage, _) = self.compaction_storage.as_ref()?;
        if owner != storage.owner_id() {
            return None;
        }
        let tenant = storage.tenant_id();
        let is_multi_tenant = tofu_front_host::auth_mode::AuthMode::current()
            == tofu_front_host::auth_mode::AuthMode::MultiUser;
        if !Self::control_tenant_matches(
            principal,
            Some(storage.owner_id()),
            tenant,
            is_multi_tenant,
        ) {
            return None;
        }
        Some((owner, tenant))
    }

    /// Unified owner/tenant scope check shared by resident Swarm and MCP
    /// control paths.
    ///
    /// - Rejects whenever `principal.tenant_id` is explicitly present and does
    ///   not equal `storage_tenant`.
    /// - Keeps multi-tenant mode fail-closed (an explicit `principal.tenant_id`
    ///   is required whenever storage is tenant-scoped).
    /// - In personal single-owner mode where `principal.tenant_id` is `None`,
    ///   admits authenticated principals (Bearer, session cookie, API key, or
    ///   open-mode admin) whose `owner_user_id` matches `storage_owner` —
    ///   never requiring `via_open_mode == true`.
    pub(super) fn control_tenant_matches(
        principal: &AuthContext,
        storage_owner: Option<u64>,
        storage_tenant: Option<u64>,
        is_multi_tenant: bool,
    ) -> bool {
        let storage_tenant_str = storage_tenant.map(|tenant| tenant.to_string());
        let principal_tenant = principal
            .tenant_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(tenant) = principal_tenant {
            return storage_tenant_str.as_deref() == Some(tenant);
        }
        if is_multi_tenant {
            return storage_tenant.is_none();
        }
        // TODO(enterprise): require explicit principal.tenant_id once personal
        // owner credentials always carry an explicit tenant scope.
        match storage_owner {
            Some(owner) => {
                principal.is_authenticated()
                    && principal
                        .owner_user_id
                        .and_then(|id| u64::try_from(id).ok())
                        == Some(owner)
            }
            None => storage_tenant.is_none(),
        }
    }

    pub(super) fn mcp_control(
        &self,
        principal: &AuthContext,
    ) -> Option<(ControlEndpoint, u64, Option<u64>)> {
        let (owner, tenant) = self.mcp_storage_scope(principal)?;
        let endpoint =
            ControlEndpoint::from_current_service_state(self.resident_control.as_ref()?).ok()?;
        Some((endpoint, owner, tenant))
    }

    pub(super) fn antigravity_turn_ready_impl(&self) -> bool {
        self.resident_turn_ready(tofu_oauth::antigravity::RESIDENT_CAPABILITY)
    }

    pub(super) fn opencode_turn_ready_impl(&self) -> bool {
        self.resident_turn_ready(tofu_oauth::opencode::RESIDENT_CAPABILITY)
    }

    pub(super) fn orchestration_worker_availability_impl(
        &self,
        owner: i64,
        role: DurableOrchestrationRole,
    ) -> DurableJobAvailability {
        let capability = match role {
            DurableOrchestrationRole::Single => None,
            DurableOrchestrationRole::LinearChain => Some("ownerScopedOrchestrationRoleChain"),
            DurableOrchestrationRole::FirstEdgeBranch => {
                Some("ownerScopedOrchestrationFirstEdgeBranch")
            }
            DurableOrchestrationRole::Checklist => Some("ownerScopedOrchestrationChecklistRole"),
            DurableOrchestrationRole::FirstEdgeChecklist => {
                Some("ownerScopedOrchestrationFirstEdgeChecklist")
            }
        };
        self.orchestration_job_availability(
            owner,
            role.worker_kind(),
            capability,
            DurableJobAvailability::ProbeUnavailable,
        )
    }

    pub(super) fn draft_research_protocol_impl(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::ResearchDraftRequest,
    ) -> Result<String, TaskExecutionFailure> {
        crate::research_protocol_draft::execute_with_resilience(
            self.compaction_storage.as_ref(),
            owner,
            request,
            self.compaction_transport(),
            Some(self.circuit_breaker()),
            self.oauth_manager(),
        )
    }

    pub(super) fn mcp_catalog_snapshot_impl(&self, principal: &AuthContext) -> Option<Vec<Value>> {
        let (endpoint, owner, tenant) = self.mcp_control(principal)?;
        let value = CommandControlClient::call(
            &endpoint,
            "mcp_catalog_snapshot",
            "",
            owner,
            json!({"tenantId": tenant}),
            None,
        )
        .ok()?;
        match value {
            Value::Array(rows) if rows.iter().all(Value::is_object) => Some(rows),
            _ => None,
        }
    }

    pub(super) fn mcp_tool_inventory_impl(
        &self,
        principal: &AuthContext,
    ) -> Option<McpToolInventory> {
        let (endpoint, owner, tenant) = self.mcp_control(principal)?;
        let value = CommandControlClient::call(
            &endpoint,
            "mcp_catalog_snapshot",
            "",
            owner,
            json!({"tenantId": tenant, "view": "management"}),
            None,
        )
        .ok()?;
        serde_json::from_value(value).ok()
    }

    pub(super) fn mcp_settings_snapshot_impl(
        &self,
        principal: &AuthContext,
    ) -> Result<Option<tofu_front_host::routes::execution::McpSettingsSnapshot>, TaskExecutionFailure>
    {
        let (owner, tenant) = self.mcp_storage_scope(principal).ok_or_else(|| {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The Settings request does not match the selected MCP owner and tenant.",
            )
        })?;
        let Some(endpoint) = self
            .resident_control
            .as_ref()
            .and_then(|path| ControlEndpoint::from_current_service_state(path).ok())
        else {
            return Ok(None);
        };
        let value = CommandControlClient::call(
            &endpoint,
            "mcp_catalog_snapshot",
            "",
            owner,
            json!({"tenantId": tenant, "view": "settings"}),
            None,
        )
        .ok();
        Ok(value.and_then(|value| serde_json::from_value(value).ok()))
    }

    pub(super) fn connect_configured_mcp_impl(
        &self,
        principal: &AuthContext,
        server: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        #[derive(serde::Deserialize)]
        struct ConnectionReceipt {
            tools: Vec<String>,
            reused: bool,
        }
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The resident MCP owner could not confirm a connection.",
            )
        };
        let (endpoint, owner, tenant) = self.mcp_control(principal).ok_or_else(unavailable)?;
        let params = match server {
            Some(server) => json!({"tenantId": tenant, "server": server}),
            None => json!({"tenantId": tenant}),
        };
        let result = CommandControlClient::call(
            &endpoint,
            "mcp_connect_configured",
            "",
            owner,
            params,
            None,
        )
        .map_err(|_| unavailable())?;
        if let Some(error) = result["error"].as_str() {
            let (status, detail) = match error {
                "mcp_server_not_found" => (
                    StatusCode::NOT_FOUND,
                    "The server is absent from the owner's MCP settings.",
                ),
                "mcp_server_disabled" => {
                    (StatusCode::CONFLICT, "The saved MCP server is disabled.")
                }
                "mcp_connect_config_changed" => (
                    StatusCode::CONFLICT,
                    "The live server uses a different configuration.",
                ),
                "mcp_config_unavailable" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The saved MCP configuration is unavailable.",
                ),
                "mcp_connect_failed" => (
                    StatusCode::BAD_GATEWAY,
                    "The MCP connector could not establish a session.",
                ),
                _ => return Err(unavailable()),
            };
            return Err(TaskExecutionFailure::new(
                status,
                error,
                "MCP connection unavailable",
                detail,
            ));
        }
        if let Some(server) = server {
            let receipt: ConnectionReceipt =
                serde_json::from_value(result).map_err(|_| unavailable())?;
            return Ok(json!({
                "server": server, "tools_count": receipt.tools.len(), "tool_names": receipt.tools,
                "execution": {"state": "connected", "reused": receipt.reused},
            }));
        }
        let connections: std::collections::BTreeMap<String, ConnectionReceipt> =
            serde_json::from_value(result["connections"].clone()).map_err(|_| unavailable())?;
        let total_tools: usize = connections
            .values()
            .map(|receipt| receipt.tools.len())
            .sum();
        let mut servers = serde_json::Map::new();
        let mut execution = serde_json::Map::new();
        for (name, receipt) in connections {
            execution.insert(
                name.clone(),
                json!({"state":"connected","reused":receipt.reused}),
            );
            servers.insert(name, json!({"tools":receipt.tools}));
        }
        Ok(json!({"servers":servers,"total_tools":total_tools,"execution":execution}))
    }

    pub(super) fn disconnect_configured_mcp_impl(
        &self,
        principal: &AuthContext,
        server: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The resident MCP owner could not confirm disconnection.",
            )
        };
        let (endpoint, owner, tenant) = self.mcp_control(principal).ok_or_else(unavailable)?;
        let params = match server {
            Some(server) => json!({"tenantId":tenant,"server":server}),
            None => json!({"tenantId":tenant}),
        };
        let result = CommandControlClient::call(
            &endpoint,
            "mcp_disconnect_configured",
            "",
            owner,
            params,
            None,
        )
        .map_err(|_| unavailable())?;
        if let Some(server) = server {
            if result["disconnected"] != Value::Bool(true) {
                return Err(unavailable());
            }
            return Ok(json!({
                "message": format!("Disconnected from \"{server}\""),
                "execution": {"state":"disconnected"},
            }));
        }
        if result["error"] == "mcp_config_unavailable" {
            return Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_config_unavailable",
                "MCP settings unavailable",
                "The owner's saved MCP servers could not be read.",
            ));
        }
        let settled: std::collections::BTreeMap<String, bool> =
            serde_json::from_value(result["disconnections"].clone()).map_err(|_| unavailable())?;
        let saved_settings_unavailable = result["saved_settings"] == "unavailable";
        let message = match (
            settled.values().all(|closed| *closed),
            saved_settings_unavailable,
        ) {
            (true, false) => "All MCP servers disconnected",
            (true, true) => "MCP sessions disconnected. The saved Settings list is unavailable.",
            (false, _) => "Some MCP sessions could not be confirmed closed",
        };
        let execution: serde_json::Map<_, _> = settled
            .into_iter()
            .map(|(name, closed)| {
                let state = if closed {
                    "disconnected"
                } else {
                    "unavailable"
                };
                (name, json!({"state":state}))
            })
            .collect();
        let mut receipt = json!({
            "message": message, "execution": execution,
        });
        if saved_settings_unavailable {
            receipt["saved_settings"] = json!("unavailable");
        }
        Ok(receipt)
    }

    pub(super) fn replace_mcp_tool_filter_impl(
        &self,
        principal: &AuthContext,
        server: &str,
        disabled_tools: &[String],
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The resident MCP owner could not confirm the tool filter.",
            )
        };
        let (endpoint, owner, tenant) = self.mcp_control(principal).ok_or_else(unavailable)?;
        let result = CommandControlClient::call(
            &endpoint,
            "mcp_replace_tool_filter",
            "",
            owner,
            json!({"tenantId":tenant,"server":server,"disabled_tools":disabled_tools}),
            None,
        )
        .map_err(|_| unavailable())?;
        if let Some(code) = result["error"].as_str() {
            let (status, detail) = match code {
                "mcp_server_not_found" => (
                    StatusCode::NOT_FOUND,
                    "The server is absent from the owner's MCP settings.",
                ),
                "mcp_config_unavailable" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The saved MCP settings could not be updated. The request can be retried.",
                ),
                _ => return Err(unavailable()),
            };
            return Err(TaskExecutionFailure::new(
                status,
                code,
                "MCP tool filter unavailable",
                detail,
            ));
        }
        let applied = result["applied"].as_bool().ok_or_else(unavailable)?;
        let summary: tofu_front_host::routes::execution::McpSettingsSummary =
            serde_json::from_value(result["mcp_tool_summary"].clone())
                .map_err(|_| unavailable())?;
        Ok(json!({
            "server":server,
            "disabled_tools":disabled_tools,
            "mcp_tool_summary":summary,
            "execution":{"state":if applied {"applied"} else {"saved"}},
        }))
    }

    pub(super) fn remove_mcp_server_impl(
        &self,
        principal: &AuthContext,
        server: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "MCP runtime unavailable",
                "The resident MCP owner could not confirm server removal.",
            )
        };
        let (endpoint, owner, tenant) = self.mcp_control(principal).ok_or_else(unavailable)?;
        let result = CommandControlClient::call(
            &endpoint,
            "mcp_remove_configured",
            "",
            owner,
            json!({"tenantId":tenant,"server":server}),
            None,
        )
        .map_err(|_| unavailable())?;
        if let Some(code) = result["error"].as_str() {
            let (status, detail) = match code {
                "mcp_connect_config_changed" => (
                    StatusCode::CONFLICT,
                    "The saved server changed during removal.",
                ),
                "mcp_config_unavailable" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The saved settings could not be updated. The request can be retried.",
                ),
                "mcp_disconnect_unconfirmed" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The server transport did not confirm shutdown. The request can be retried.",
                ),
                _ => return Err(unavailable()),
            };
            return Err(TaskExecutionFailure::new(
                status,
                code,
                "MCP server removal unavailable",
                detail,
            ));
        }
        if result["removed"].as_bool() != Some(true) {
            return Err(unavailable());
        }
        Ok(json!({
            "message":format!("Server \"{server}\" removed"),
            "execution":{"state":"removed"},
        }))
    }

    pub(super) fn trading_replay_worker_availability_impl(
        &self,
        owner: i64,
    ) -> DurableJobAvailability {
        let capability = self.sidecar_health_capability("ownerScopedWorkerClaims");
        self.orchestration_job_availability(
            owner,
            tofu_storage_client::trading_replay_job::kind(),
            capability,
            DurableJobAvailability::Unsupported,
        )
    }

    pub(super) fn research_review_worker_availability_impl(
        &self,
        owner: i64,
    ) -> DurableJobAvailability {
        let capability = self.sidecar_health_capability("ownerScopedWorkerClaims");
        self.orchestration_job_availability(
            owner,
            tofu_front_host::RESEARCH_REVIEW_JOB_KIND,
            capability,
            DurableJobAvailability::ProbeUnavailable,
        )
    }

    pub(super) fn research_ideate_worker_availability_impl(
        &self,
        owner: i64,
    ) -> DurableJobAvailability {
        let capability = self.sidecar_health_capability("ownerScopedWorkerClaims");
        self.orchestration_job_availability(
            owner,
            tofu_front_host::RESEARCH_IDEATE_JOB_KIND,
            capability,
            DurableJobAvailability::ProbeUnavailable,
        )
    }

    pub(super) fn survey_worker_availability_impl(
        &self,
        owner: i64,
        job_kind: &str,
    ) -> DurableJobAvailability {
        let capability = self.sidecar_health_capability("ownerScopedWorkerClaims");
        self.orchestration_job_availability(
            owner,
            job_kind,
            capability,
            DurableJobAvailability::Unsupported,
        )
    }

    pub(super) fn run_project_checker_impl(
        &self,
        owner: i64,
        project: &std::path::Path,
        definition: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        let authenticated = u64::try_from(owner).is_ok_and(|owner| {
            self.compaction_storage
                .as_ref()
                .is_some_and(|(client, _)| client.owner_id() == owner)
        });
        if !authenticated {
            return Err(Self::failure(HostError::UnauthorizedOwner));
        }
        Ok(tofu_core_rs::engine::tools::command::execute_registered_checker(project, definition))
    }

    pub(super) fn integration_worker_available_impl(&self, owner: i64) -> bool {
        let capability = self.sidecar_health_capability("ownerScopedProjectIntegration");
        self.supports_orchestration_jobs(
            owner,
            tofu_front_host::PROJECT_INTEGRATION_JOB_KIND,
            capability,
        )
    }

    pub(super) fn update_project_integration_refs_impl(
        &self,
        owner: i64,
        project: &std::path::Path,
        action: tofu_project::git_lanes_engine::IntegrationRefAction,
    ) -> Result<Value, TaskExecutionFailure> {
        use tofu_core_rs::engine::cancel::CancelToken;
        use tofu_core_rs::engine::tools::command::verify_project_integration_gate;
        use tofu_core_rs::engine::tools::project_checkers::ProjectCheckers;
        use tofu_project::error::ProjectError;
        use tofu_project::git_lanes_engine::update_integration_refs;

        let Some((client, _)) = self
            .compaction_storage
            .as_ref()
            .filter(|(client, _)| u64::try_from(owner).ok() == Some(client.owner_id()))
        else {
            return Err(Self::failure(HostError::UnauthorizedOwner));
        };
        let cancel = CancelToken::new();
        update_integration_refs(
            project,
            action,
            || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX)
            },
            |transaction, base, target, command| {
                let (paths, retained) = transaction.change_inventory(base, target)?;
                let checkers = if matches!(
                    action,
                    tofu_project::git_lanes_engine::IntegrationRefAction::Promote { .. }
                ) {
                    let project_key = transaction
                        .project_root()
                        .to_str()
                        .ok_or_else(|| ProjectError::value("Invalid project path"))?;
                    Some(ProjectCheckers::load(client, project_key, "", "release")?)
                } else {
                    None
                };
                verify_project_integration_gate(
                    transaction,
                    base,
                    target,
                    &paths,
                    &retained,
                    command,
                    checkers.as_ref(),
                    &cancel,
                )
            },
        )
        .map_err(|error| {
            TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "integration_ref_update_refused",
                "Integration ref update refused",
                error.to_string(),
            )
        })
    }
}
