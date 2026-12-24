//! Resolve a model deployment's old and new registered connections for review.
//! Admission, credential grants, and publication stay with model routing.

use crate::service_cutover::{readiness_url, service_endpoint, ServiceTarget};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConnection {
    pub id: String,
    pub target: ServiceTarget,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCutover {
    pub deployment: String,
    pub offering: String,
    pub provider_access: String,
    pub wire_model: String,
    pub before: ModelConnection,
    pub after: ModelConnection,
}

fn row<'a>(document: &'a Value, collection: &str, field: &str, id: &str) -> Option<&'a Value> {
    document[collection]
        .as_array()?
        .iter()
        .find(|row| row[field].as_str() == Some(id))
}

fn text<'a>(row: &'a Value, field: &str) -> Result<&'a str, String> {
    row[field]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("The registered model route is missing {field}."))
}

fn connection(document: &Value, id: &str, health: Option<&str>) -> Result<ModelConnection, String> {
    let connection = row(document, "connections", "connection_id", id)
        .ok_or("Select a registered model connection.")?;
    let endpoint = service_endpoint(text(connection, "base_url")?)?;
    let mut catalog = endpoint.clone();
    catalog
        .path_segments_mut()
        .map_err(|_| "Invalid model connection base URL.")?
        .pop_if_empty()
        .push("models");
    let catalog = readiness_url(endpoint.as_str(), Some(health.unwrap_or(catalog.as_str())))?;
    Ok(ModelConnection {
        id: id.into(),
        target: ServiceTarget {
            endpoint: endpoint.to_string(),
            readiness: catalog.to_string(),
        },
    })
}

fn by_model<'a>(document: &'a Value, model: &str) -> Result<&'a Value, String> {
    let mut matches = document["deployments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|route| {
            route["wire_model_id"] == model
                || route["offering_id"]
                    .as_str()
                    .and_then(|id| row(document, "offerings", "offering_id", id))
                    .is_some_and(|offering| {
                        let reference = &offering["model"];
                        reference["model_id"] == model
                            || reference["creator_id"]
                                .as_str()
                                .zip(reference["model_id"].as_str())
                                .is_some_and(|(creator, name)| model == format!("{creator}/{name}"))
                    })
        });
    let route = matches
        .next()
        .ok_or("Select a registered model or deployment.")?;
    if matches.next().is_some() {
        return Err(
            "This model has several deployments. Use the deployment ID for the connection to move."
                .into(),
        );
    }
    Ok(route)
}

impl ModelCutover {
    pub fn plan(
        document: &Value,
        deployment: &str,
        target: &str,
        health: Option<&str>,
    ) -> Result<Self, String> {
        let route = match row(document, "deployments", "deployment_id", deployment) {
            Some(route) => route,
            None => by_model(document, deployment)?,
        };
        let deployment = text(route, "deployment_id")?;
        let offering_id = text(route, "offering_id")?;
        let offering = row(document, "offerings", "offering_id", offering_id)
            .ok_or("The deployment's model offering is missing.")?;
        let provider_access = text(offering, "provider_access_id")?;
        let before = connection(document, text(route, "connection_id")?, None)?;
        let after = connection(document, target, health)?;
        if before.id == after.id {
            return Err("The deployment already uses that connection.".into());
        }
        let cutover = Self {
            deployment: deployment.into(),
            offering: offering_id.into(),
            provider_access: provider_access.into(),
            wire_model: text(route, "wire_model_id")?.into(),
            before,
            after,
        };
        cutover.validate_connections(document)?;
        Ok(cutover)
    }

    pub fn reverse(&self) -> Self {
        Self {
            before: self.after.clone(),
            after: self.before.clone(),
            ..self.clone()
        }
    }

    fn validate_connections(&self, document: &Value) -> Result<(), String> {
        let old = row(document, "connections", "connection_id", &self.before.id)
            .ok_or("The original connection is no longer registered.")?;
        let target = row(document, "connections", "connection_id", &self.after.id)
            .ok_or("The destination connection is no longer registered.")?;
        for entry in [old, target] {
            if entry["provider_access_id"] != self.provider_access
                || !entry["adapter"].is_null()
                || (!entry["location"].is_null() && entry["location"]["transport"] != "direct")
            {
                return Err(
                    "Select direct connections in the deployment's existing provider access."
                        .into(),
                );
            }
        }
        if target["enabled"] != true {
            return Err("The target model connection is disabled.".into());
        }
        if old["protocol"] != target["protocol"]
            || !matches!(
                target["protocol"].as_str(),
                Some("openai" | "openai_responses" | "local")
            )
        {
            return Err("Both model connections need the same OpenAI-compatible protocol.".into());
        }
        if service_endpoint(text(old, "base_url")?)?.as_str() != self.before.target.endpoint
            || service_endpoint(text(target, "base_url")?)?.as_str() != self.after.target.endpoint
        {
            return Err(
                "A registered model endpoint has changed. Review the current connection.".into(),
            );
        }
        readiness_url(
            &self.after.target.endpoint,
            Some(&self.after.target.readiness),
        )?;
        Ok(())
    }

    pub fn apply(&self, document: &mut Value) -> Result<(), String> {
        self.validate_connections(document)?;
        let routes = document["deployments"]
            .as_array_mut()
            .ok_or("Model deployments are unavailable.")?;
        if routes.iter().any(|route| {
            route["deployment_id"] != self.deployment
                && route["offering_id"] == self.offering
                && route["connection_id"] == self.after.id
                && route["wire_model_id"] == self.wire_model
        }) {
            return Err(
                "The destination already contains a deployment with the same model request name."
                    .into(),
            );
        }
        let route = routes
            .iter_mut()
            .find(|route| route["deployment_id"] == self.deployment)
            .ok_or("The selected model deployment is no longer registered.")?;
        if route["offering_id"] != self.offering
            || route["wire_model_id"] != self.wire_model
            || route["connection_id"] != self.before.id
        {
            return Err("The model deployment changed. Review its current connection.".into());
        }
        route["connection_id"] = Value::String(self.after.id.clone());
        // The existing inference probe describes the old connection. The new
        // endpoint has catalog evidence and can collect its own inference probe.
        route["probe_status"] = Value::String("unprobed".into());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_doc() -> Value {
        json!({
            "offerings": [{
                "offering_id": "off-1",
                "provider_access_id": "pa-1",
                "model": {"creator_id": "acme", "model_id": "coder-70b"}
            }],
            "connections": [
                {
                    "connection_id": "conn-a",
                    "provider_access_id": "pa-1",
                    "base_url": "http://gpu-a.internal:8000/v1",
                    "protocol": "openai",
                    "enabled": true,
                    "adapter": null,
                    "location": {"transport": "direct"}
                },
                {
                    "connection_id": "conn-b",
                    "provider_access_id": "pa-1",
                    "base_url": "http://gpu-b.internal:8000/v1",
                    "protocol": "openai",
                    "enabled": true,
                    "adapter": null,
                    "location": null
                },
                {
                    "connection_id": "conn-disabled",
                    "provider_access_id": "pa-1",
                    "base_url": "http://gpu-c.internal:8000/v1",
                    "protocol": "openai",
                    "enabled": false,
                    "adapter": null,
                    "location": null
                },
                {
                    "connection_id": "conn-other-proto",
                    "provider_access_id": "pa-1",
                    "base_url": "http://gpu-d.internal:8000/v1",
                    "protocol": "anthropic",
                    "enabled": true,
                    "adapter": null,
                    "location": null
                },
                {
                    "connection_id": "conn-other-access",
                    "provider_access_id": "pa-2",
                    "base_url": "http://gpu-e.internal:8000/v1",
                    "protocol": "openai",
                    "enabled": true,
                    "adapter": null,
                    "location": null
                }
            ],
            "deployments": [{
                "deployment_id": "dep-1",
                "offering_id": "off-1",
                "connection_id": "conn-a",
                "wire_model_id": "acme-coder",
                "probe_status": "verified"
            }]
        })
    }

    #[test]
    fn model_cutover_resolves_by_model_alias_applies_resets_probe_and_reverses() {
        let mut doc = sample_doc();

        // Resolves deployment by creator/model_id alias and computes default /models readiness URL.
        let cutover = ModelCutover::plan(&doc, "acme/coder-70b", "conn-b", None).unwrap();
        assert_eq!(cutover.deployment, "dep-1");
        assert_eq!(cutover.before.id, "conn-a");
        assert_eq!(cutover.after.id, "conn-b");
        assert_eq!(
            cutover.after.target.readiness,
            "http://gpu-b.internal:8000/v1/models"
        );

        // Apply moves connection_id and resets probe_status to unprobed.
        cutover.apply(&mut doc).unwrap();
        assert_eq!(doc["deployments"][0]["connection_id"], json!("conn-b"));
        assert_eq!(doc["deployments"][0]["probe_status"], json!("unprobed"));

        // Re-applying fails CAS check because connection_id already moved.
        assert!(cutover
            .apply(&mut doc)
            .unwrap_err()
            .contains("model deployment changed"));

        // Reverse restores conn-a cleanly.
        cutover.reverse().apply(&mut doc).unwrap();
        assert_eq!(doc["deployments"][0]["connection_id"], json!("conn-a"));
    }

    #[test]
    fn model_cutover_refuses_same_disabled_mismatched_protocol_cross_access_and_duplicate_target() {
        let mut doc = sample_doc();

        assert_eq!(
            ModelCutover::plan(&doc, "dep-1", "conn-a", None).unwrap_err(),
            "The deployment already uses that connection."
        );
        assert_eq!(
            ModelCutover::plan(&doc, "dep-1", "conn-disabled", None).unwrap_err(),
            "The target model connection is disabled."
        );
        assert!(ModelCutover::plan(&doc, "dep-1", "conn-other-proto", None)
            .unwrap_err()
            .contains("same OpenAI-compatible protocol"));
        assert!(ModelCutover::plan(&doc, "dep-1", "conn-other-access", None)
            .unwrap_err()
            .contains("existing provider access"));

        // Drift in destination base_url after planning is caught during apply.
        let cutover = ModelCutover::plan(&doc, "dep-1", "conn-b", None).unwrap();
        doc["connections"][1]["base_url"] = json!("http://gpu-b-changed.internal:8000/v1");
        assert!(cutover
            .apply(&mut doc)
            .unwrap_err()
            .contains("registered model endpoint has changed"));

        // Ambiguous model name across two deployments requires explicit deployment_id.
        doc["connections"][1]["base_url"] = json!("http://gpu-b.internal:8000/v1");
        doc["deployments"].as_array_mut().unwrap().push(json!({
            "deployment_id": "dep-2",
            "offering_id": "off-1",
            "connection_id": "conn-b",
            "wire_model_id": "acme-coder",
            "probe_status": "verified"
        }));
        assert!(ModelCutover::plan(&doc, "acme-coder", "conn-b", None)
            .unwrap_err()
            .contains("several deployments"));
        assert!(cutover
            .apply(&mut doc)
            .unwrap_err()
            .contains("already contains a deployment with the same model request name"));
    }
}
