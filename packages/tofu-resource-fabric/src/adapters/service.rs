//! Service / model-resource adapter.
//!
//! Model inference is located independently from the workspace: a model
//! service may live on a GPU node, on the Home, or behind an owner-registered
//! endpoint. Reachability is decided here without ever moving credentials.

use crate::access::{support, AccessKind};
use crate::capability::{Capability, MODEL_INVOKE, MODEL_SERVE};
use crate::domain::{Inventory, ResourceKind};
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ServiceId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTransport {
    /// The Home can reach the registered endpoint directly.
    Direct,
    /// The request travels through the node's native bridge.
    NodeService,
    /// The request travels through the node's controlled egress adapter.
    Egress,
}

/// Model-routing v2 `Connection` extended with its resource location. The
/// credential is a reference into the existing vault; this crate never sees a
/// secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelLocation {
    pub connection_id: String,
    pub node_id: NodeId,
    pub service_id: ServiceId,
    pub transport: ModelTransport,
}

impl ModelLocation {
    pub fn validate(&self) -> Result<()> {
        if self.connection_id.is_empty() || self.connection_id.len() > 128 {
            return Err(FabricError::new(
                codes::INVALID,
                "connection_id must be 1..=128 bytes",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Reachability {
    Reachable {
        access: AccessKind,
        endpoint_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caveat: Option<String>,
    },
    Unreachable {
        reason: String,
    },
}

/// Resolve one model connection to a reachable access path.
///
/// `Direct` needs a healthy service access path even when the node's bridge is
/// offline: a model endpoint and a filesystem are independent resources.
pub fn resolve_model_location(
    inventory: &Inventory,
    location: &ModelLocation,
) -> Result<Reachability> {
    location.validate()?;
    let node = inventory.node(&location.node_id).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_NODE,
            format!("node {} is not registered", location.node_id),
        )
    })?;
    let (_, resource) = inventory
        .node(&location.node_id)
        .and_then(|node| {
            node.resources
                .iter()
                .find(|resource| {
                    resource.kind == ResourceKind::ModelService
                        && resource
                            .model_service()
                            .is_some_and(|service| service.service_id == location.service_id)
                })
                .map(|resource| (node, resource))
        })
        .ok_or_else(|| {
            FabricError::new(
                codes::UNKNOWN_RESOURCE,
                format!(
                    "node {} has no model service {}",
                    location.node_id, location.service_id
                ),
            )
        })?;
    let service = resource.model_service().ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_RESOURCE,
            format!("resource {} is not a model service", resource.id),
        )
    })?;
    if !resource.health.is_usable() {
        return Ok(Reachability::Unreachable {
            reason: format!("model service {} is not healthy", location.service_id),
        });
    }
    let required: Capability = crate::capability::capability(MODEL_INVOKE);
    match location.transport {
        ModelTransport::Direct => {
            let access = node
                .access
                .iter()
                .filter(|path| path.is_usable() && path.kind == AccessKind::Service)
                .find(|path| support(path.kind, &required).is_possible());
            match access {
                Some(_path) => Ok(Reachability::Reachable {
                    access: AccessKind::Service,
                    endpoint_ref: service.endpoint_ref.clone(),
                    caveat: support(AccessKind::Service, &required)
                        .caveat()
                        .map(str::to_string),
                }),
                None => Ok(Reachability::Unreachable {
                    reason: format!(
                        "model service {} has no healthy service access path",
                        location.service_id
                    ),
                }),
            }
        }
        ModelTransport::NodeService | ModelTransport::Egress => {
            let access = node
                .access
                .iter()
                .filter(|path| path.is_usable() && path.kind == AccessKind::Native)
                .find(|path| {
                    support(path.kind, &required).is_possible()
                        && support(path.kind, &crate::capability::capability(MODEL_SERVE))
                            .is_possible()
                });
            match access {
                Some(_path) => Ok(Reachability::Reachable {
                    access: AccessKind::Native,
                    endpoint_ref: service.endpoint_ref.clone(),
                    caveat: Some(
                        "the node forwards only its registered model service, not arbitrary HTTP"
                            .into(),
                    ),
                }),
                None => Ok(Reachability::Unreachable {
                    reason: format!(
                        "node {} has no usable native path for its model service",
                        node.id
                    ),
                }),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCallRequest {
    pub location: ModelLocation,
    pub model: String,
    pub protocol: String,
}

impl ModelCallRequest {
    pub fn validate(&self, inventory: &Inventory) -> Result<()> {
        let (_, resource) = inventory
            .node(&self.location.node_id)
            .and_then(|node| {
                node.resources
                    .iter()
                    .find(|resource| {
                        resource
                            .model_service()
                            .is_some_and(|service| service.service_id == self.location.service_id)
                    })
                    .map(|resource| (node, resource))
            })
            .ok_or_else(|| {
                FabricError::new(
                    codes::UNKNOWN_RESOURCE,
                    format!(
                        "model service {} is not registered",
                        self.location.service_id
                    ),
                )
            })?;
        let service = resource.model_service().expect("filtered by service_id");
        if !service.models.is_empty() && !service.models.contains(&self.model) {
            return Err(FabricError::new(
                codes::INVALID,
                format!(
                    "model {} is not offered by service {}",
                    self.model, self.location.service_id
                ),
            ));
        }
        if !service.protocols.is_empty() && !service.protocols.contains(&self.protocol) {
            return Err(FabricError::new(
                codes::INVALID,
                format!(
                    "protocol {} is not offered by service {}",
                    self.protocol, self.location.service_id
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::fixture_inventory;

    #[test]
    fn a_direct_model_endpoint_survives_an_offline_bridge() {
        let mut inventory = fixture_inventory();
        let index = inventory
            .nodes
            .iter()
            .position(|node| node.id.as_str() == "model-server")
            .unwrap();
        // The node's bridge is offline; its service access path is healthy.
        inventory.nodes[index].access[0].health = crate::access::Health::Offline;
        let location = ModelLocation {
            connection_id: "conn-1".into(),
            node_id: NodeId::parse("model-server").unwrap(),
            service_id: ServiceId::parse("local-llm").unwrap(),
            transport: ModelTransport::Direct,
        };
        let reachable = resolve_model_location(&inventory, &location).unwrap();
        assert!(matches!(
            reachable,
            Reachability::Reachable {
                access: AccessKind::Service,
                ..
            }
        ));
    }

    #[test]
    fn node_service_requires_a_native_path() {
        let mut inventory = fixture_inventory();
        let index = inventory
            .nodes
            .iter()
            .position(|node| node.id.as_str() == "model-server")
            .unwrap();
        for access in &mut inventory.nodes[index].access {
            access.health = crate::access::Health::Offline;
        }
        let location = ModelLocation {
            connection_id: "conn-2".into(),
            node_id: NodeId::parse("model-server").unwrap(),
            service_id: ServiceId::parse("local-llm").unwrap(),
            transport: ModelTransport::NodeService,
        };
        assert!(matches!(
            resolve_model_location(&inventory, &location).unwrap(),
            Reachability::Unreachable { .. }
        ));
    }

    #[test]
    fn an_unknown_model_or_protocol_is_refused() {
        let inventory = fixture_inventory();
        let mut request = ModelCallRequest {
            location: ModelLocation {
                connection_id: "conn-1".into(),
                node_id: NodeId::parse("model-server").unwrap(),
                service_id: ServiceId::parse("local-llm").unwrap(),
                transport: ModelTransport::Direct,
            },
            model: "not-offered".into(),
            protocol: "openai".into(),
        };
        let model_err = request.validate(&inventory).unwrap_err();
        assert_eq!(model_err.code, codes::INVALID);
        assert!(model_err.message.contains("not-offered"));

        request.model = "qwen".into();
        request.protocol = "grpc".into();
        let proto_err = request.validate(&inventory).unwrap_err();
        assert_eq!(proto_err.code, codes::INVALID);
        assert!(proto_err.message.contains("grpc"));
    }

    #[test]
    fn reachability_never_carries_a_credential() {
        let inventory = fixture_inventory();
        let location = ModelLocation {
            connection_id: "conn-1".into(),
            node_id: NodeId::parse("model-server").unwrap(),
            service_id: ServiceId::parse("local-llm").unwrap(),
            transport: ModelTransport::Direct,
        };
        let reachable = resolve_model_location(&inventory, &location).unwrap();
        let encoded = serde_json::to_string(&reachable).unwrap();
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("credential"));
    }
}
