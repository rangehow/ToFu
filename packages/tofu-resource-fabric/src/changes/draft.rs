//! Input boundary for resource reviews. Selectors are resolved before storing
//! the canonical, approval-ready intent.

use super::{
    ChangeIntent, NamedServiceAccessRequest, NamedServiceMoveRequest, NamedServiceRequest,
    PairedWorkspaceRequest,
};
use crate::migration::selection::WorkspaceMoveSelection;
use serde_json::{Map, Value};

pub enum DraftRequest {
    Exact(ChangeIntent),
    MoveWorkspace(WorkspaceMoveSelection),
    RegisterPairedWorkspace(PairedWorkspaceRequest),
    ShareNamedService(NamedServiceRequest),
    MoveNamedService(NamedServiceMoveRequest),
    ExtendNamedServiceAccess(NamedServiceAccessRequest),
    ApproveCommandAccess(Vec<DraftRequest>),
}

impl DraftRequest {
    pub fn parse(input: &Value, invalid_exact: &str) -> Result<Self, String> {
        if input["operation"] == "approve_command_access" {
            let Some(changes) = input["changes"]
                .as_array()
                .filter(|changes| changes.len() >= 2 && input.as_object().map_or(0, Map::len) == 2)
            else {
                return Err("Provide at least two command access prerequisites.".into());
            };
            let requests = changes
                .iter()
                .map(|change| match change["operation"].as_str() {
                    Some(
                        "enable_workspace_execution"
                        | "share_public_page"
                        | "share_public_page_from_site"
                        | "share_named_service"
                        | "extend_named_service_access",
                    ) => Self::parse(change, invalid_exact),
                    Some("set_public_web_audience") if change["paired_nodes"] == true => {
                        Self::parse(change, invalid_exact)
                    }
                    _ => Err("Only command access prerequisites can be grouped.".into()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Self::ApproveCommandAccess(requests));
        }
        if input["operation"] == "move_named_service" {
            return Err(invalid_exact.to_owned());
        }
        if input["operation"] == "move_service" && input.get("destination_node").is_some() {
            let mut fields = input.as_object().ok_or(invalid_exact)?.clone();
            fields.remove("operation");
            return serde_json::from_value(Value::Object(fields))
                .map(Self::MoveNamedService)
                .map_err(|_| "Specify the service ID and destination paired node, with its endpoint when needed.".into());
        }
        if input["operation"] == "extend_named_service_access" {
            let mut fields = input.as_object().ok_or(invalid_exact)?.clone();
            fields.remove("operation");
            return serde_json::from_value(Value::Object(fields))
                .map(Self::ExtendNamedServiceAccess)
                .map_err(|_| {
                    "Use the service, paired node and grant returned by placement.".into()
                });
        }
        if input["operation"] == "share_named_service" {
            let mut fields = input.as_object().ok_or(invalid_exact)?.clone();
            fields.remove("operation");
            return serde_json::from_value(Value::Object(fields))
                .map(Self::ShareNamedService)
                .map_err(|_| "Use share_named_service with a service ID or address, an optional offer or endpoint, and the requested paired-node access.".into());
        }
        if let Some(selection) = input.get("paired_workspace") {
            if input["operation"] != "register_workspace"
                || input.as_object().map_or(0, Map::len) != 2
            {
                return Err("Use register_workspace with either paired_workspace or explicit directory fields.".into());
            }
            return serde_json::from_value(selection.clone())
                .map(Self::RegisterPairedWorkspace)
                .map_err(|_| {
                    "Specify the paired node and the advertised directory if needed.".into()
                });
        }
        if let Some(selection) = input.get("selection") {
            if input["operation"] != "move_workspace" || input.as_object().map_or(0, Map::len) != 2
            {
                return Err(
                    "Use move_workspace with either selection or explicit resource IDs.".into(),
                );
            }
            return serde_json::from_value(selection.clone())
                .map(Self::MoveWorkspace)
                .map_err(|_| "Specify the registered workspace and destination node.".into());
        }
        serde_json::from_value(input.clone())
            .map(Self::Exact)
            .map_err(|_| invalid_exact.to_owned())
    }

    pub fn needs_config(&self) -> bool {
        !matches!(self, Self::Exact(intent) if matches!(intent, ChangeIntent::PrepareColab { .. }) || intent.uses_model_routing())
    }
}
