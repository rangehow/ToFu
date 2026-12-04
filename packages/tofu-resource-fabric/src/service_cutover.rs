//! Plan a stable service registration's endpoint update or rollback.
//! Network proof, confirmation, and config CAS remain with the calling port.

use crate::{
    inventory::ServiceNodeProjection, registered::config_list, service::ServiceEntry, Health,
    NodeId, ServiceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use url::Url;

/// URL normalization shared by registration, cutover, and the readiness probe.
pub fn service_endpoint(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|_| "Provide an absolute HTTP(S) service URL.")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.as_str().len() > 2048
    {
        return Err(
            "Provide an HTTP(S) endpoint without credentials, query parameters or a fragment."
                .into(),
        );
    }
    Ok(url)
}

pub fn readiness_url(endpoint: &str, health: Option<&str>) -> Result<Url, String> {
    let endpoint = service_endpoint(endpoint)?;
    let health = match health {
        Some(health) => service_endpoint(health)?,
        None => return Ok(endpoint),
    };
    if health.origin() != endpoint.origin() {
        return Err("The readiness URL must use the destination's scheme, host, and port.".into());
    }
    Ok(health)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceTarget {
    pub endpoint: String,
    pub readiness: String,
}

impl ServiceTarget {
    pub fn new(endpoint: &str, health: Option<&str>) -> Result<Self, String> {
        Ok(Self {
            endpoint: service_endpoint(endpoint)?.to_string(),
            readiness: readiness_url(endpoint, health)?.to_string(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceCutover {
    pub service: ServiceId,
    pub node: NodeId,
    pub before: ServiceTarget,
    pub after: ServiceTarget,
}

impl ServiceCutover {
    pub fn plan(
        config: &Map<String, Value>,
        service: &ServiceId,
        after: ServiceTarget,
    ) -> Result<Self, String> {
        let nodes: Vec<ServiceNodeProjection> = config_list(config, "service_nodes")?;
        let mut matches = nodes.iter().flat_map(|node| {
            node.services
                .iter()
                .filter(|entry| entry.service_id == *service)
                .map(move |entry| (node, entry))
        });
        let (node, registration) = matches
            .next()
            .ok_or("Select a registered external service.")?;
        if matches.next().is_some() {
            return Err("The service ID is registered on more than one node.".into());
        }
        let before = ServiceTarget::new(&registration.endpoint_ref, None)?;
        if before.endpoint == after.endpoint {
            return Err("The selected endpoint is already active for this service.".into());
        }
        if !matches!(registration.protocol.as_str(), "http" | "https") {
            return Err(
                "This service needs an HTTP or HTTPS registration for endpoint cutover.".into(),
            );
        }
        Ok(Self {
            node: node.node_id.clone(),
            service: service.clone(),
            before,
            after,
        })
    }

    pub fn reverse(&self) -> Self {
        Self {
            service: self.service.clone(),
            node: self.node.clone(),
            before: self.after.clone(),
            after: self.before.clone(),
        }
    }

    /// Apply only to the exact service registration reviewed. Existing service
    /// dependencies and the stable resource/registry identity follow the URL.
    pub fn apply(&self, config: &mut Map<String, Value>) -> Result<(), String> {
        let mut nodes: Vec<ServiceNodeProjection> = config_list(config, "service_nodes")?;
        let node = nodes
            .iter_mut()
            .find(|node| node.node_id == self.node)
            .ok_or("The registered service node changed.")?;
        let singleton = node.services.len() == 1 && node.model_services.is_empty();
        let service = node
            .services
            .iter_mut()
            .find(|service| service.service_id == self.service)
            .ok_or("The selected service registration changed.")?;
        let old_url = service_endpoint(&service.endpoint_ref)?;
        let new_url = service_endpoint(&self.after.endpoint)?;
        if old_url.as_str() != self.before.endpoint {
            return Err(
                "A later change moved the service endpoint. Review the current service.".into(),
            );
        }
        // Cutover verifies the target with its dedicated readiness URL.
        readiness_url(new_url.as_str(), Some(&self.after.readiness))?;
        service.endpoint_ref = new_url.to_string();
        service.protocol = new_url.scheme().into();
        service.health = Health::Healthy;
        if singleton {
            node.health = Health::Healthy;
        }

        let mut topology: Vec<ServiceEntry> = config_list(config, "services")?;
        if let Some(entry) = topology.iter_mut().find(|entry| entry.id == self.service) {
            if entry.node_id != self.node || entry.endpoint_ref.as_deref() != Some(old_url.as_str())
            {
                return Err(
                    "The service topology points to a different registered endpoint.".into(),
                );
            }
            entry.endpoint_ref = Some(new_url.to_string());
            entry.protocol = new_url.scheme().into();
            entry.health = Health::Healthy;
        }
        config.insert("service_nodes".into(), json!(nodes));
        config.insert("services".into(), json!(topology));
        Ok(())
    }
}
