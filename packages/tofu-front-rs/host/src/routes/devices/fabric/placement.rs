//! Read-only placement advice from the same live Home that admits resource use.

use super::{build_inventory, load_config, now_millis, NativeRoutes};
use super::workspace_file::WorkspaceCommandTarget;
use serde_json::Value;
use std::io;
use tofu_resource_fabric::{
    error::{codes, FabricError, Result},
    placement_advice::{self, AdviceRequest},
};

impl NativeRoutes {
    pub(crate) async fn advise_resource_placement(
        &self,
        owner: i64,
        request: AdviceRequest,
    ) -> Result<Value> {
        let unavailable = || {
            FabricError::new(
                codes::NO_CANDIDATE,
                "The Home resource inventory is unavailable.",
            )
        };
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let inventory = build_inventory(self, owner, &config)
            .await
            .map_err(|_| unavailable())?
            .map_err(|detail| unavailable().with_reason(detail))?;
        let now = now_millis() as f64 / 1000.0;
        let mut advice = placement_advice::advise(&inventory, request, now)?;
        if let Some(command) = advice.command {
            let target = self
                .workspace_command_target(
                    owner,
                    &inventory,
                    &config,
                    &command.cwd,
                    &command.services,
                    now,
                    false,
                )
                .await
                .map_err(command_refusal)?;
            match target {
                WorkspaceCommandTarget::Local(path) => {
                    self.open_home_workspace(&inventory, &path).await.map_err(command_refusal)?;
                    if !command.services.is_empty() {
                        let network = tofu_resource_fabric::network::relay_socket::CommandNetworkRequest::from_services(&command.services);
                        self.admit_home_command_network(owner, &network).await.map_err(command_refusal)?;
                    }
                }
                WorkspaceCommandTarget::Paired { path, link, http } => {
                    let mut tcp = command.services.service_ids();
                    tcp.retain(|id| !http.contains(id));
                    if !tcp.is_empty() {
                        self.check_tcp_service_placement(owner, &link, &path.node_id, &config, &tcp).await?;
                    }
                }
            }
            advice.summary["execution"]["run_command"] = command.arguments();
        }
        Ok(advice.summary)
    }
}

fn command_refusal(error: io::Error) -> FabricError {
    if let Some(fabric) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<FabricError>())
    {
        return fabric.clone();
    }
    let code = match error.kind() {
        io::ErrorKind::PermissionDenied => codes::UNAUTHORIZED,
        io::ErrorKind::Unsupported | io::ErrorKind::NotConnected => codes::NO_ACCESS_PATH,
        _ => codes::NO_CANDIDATE,
    };
    FabricError::new(code, error.to_string())
}
