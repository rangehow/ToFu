//! Read-only lookup of an owner's registered resources from ordinary chat.

use super::storage_tools::{storage_err_run, StorageToolContext};
use super::ProductionToolPort;
use crate::engine::types::ToolRun;
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_resource_fabric::{inventory::NativeNodeProjection, registered, NodeId};

const DESCRIPTION: &str =
    "Find a registered Tofu resource by name or stable ID. Returns registration facts.";

fn query_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"query": {"type": "string", "description": "Part of a resource ID, name, type, or node name."}},
        "additionalProperties": false
    })
}

impl ProductionToolPort {
    pub fn with_resource_query(mut self) -> Self {
        self.tool_schemas
            .insert("resource_query".into(), query_schema());
        self
    }

    pub fn resource_query_spec() -> Value {
        json!({"type": "function", "function": {
            "name": "resource_query", "description": DESCRIPTION, "parameters": query_schema()
        }})
    }
}

fn invalid_registration() -> ToolRun {
    ToolRun::Finished {
        output: "The resource configuration could not be read. Inspect it in Resources.".into(),
        is_error: true,
    }
}

pub(super) fn query(ctx: &StorageToolContext<'_>, args: &Value) -> ToolRun {
    if let Err(error) = ctx.verify_owner() {
        return error;
    }
    let request =
        json!({"namespace": registered::CONFIG_NAMESPACE, "key": ctx.owner_user_id.to_string()});
    let response = match ctx
        .client
        .query("record.get", request.as_object(), None, None)
    {
        Ok(value) => value,
        Err(error) => return storage_err_run("resource_query", error),
    };
    let empty = Map::new();
    let config = if response.is_null() {
        &empty
    } else if let Some(config) = response["value"].as_object() {
        config
    } else {
        return invalid_registration();
    };
    let mut native_nodes = Vec::new();
    let prefix = format!("{}:", ctx.owner_user_id);
    let mut after = String::new();
    loop {
        const STORAGE_MAX_RECORD_PAGE: usize = 1000;
        let request = json!({
            "namespace": "desktop.node.v1", "prefix": prefix,
            "after_key": after, "limit": STORAGE_MAX_RECORD_PAGE,
        });
        let result = match ctx
            .client
            .query("record.list", request.as_object(), None, None)
        {
            Ok(value) => value,
            Err(error) => return storage_err_run("resource_query", error),
        };
        let Some(page) = result.as_array() else {
            return invalid_registration();
        };
        for row in page {
            let Some(key) = row["key"].as_str().filter(|key| key.starts_with(&prefix)) else {
                return invalid_registration();
            };
            let node = &row["value"];
            if node["owner"].as_u64() != Some(ctx.owner_user_id) {
                return invalid_registration();
            }
            after = key.into();
            if node["state"] != "active" {
                continue;
            }
            let Some(id) = node["nodeId"].as_str() else {
                return invalid_registration();
            };
            let Ok(node_id) = NodeId::parse(id) else {
                return invalid_registration();
            };
            native_nodes.push(NativeNodeProjection {
                node_id,
                name: node["name"].as_str().unwrap_or(id).into(),
                online: false,
                labels: Default::default(),
                roots: vec![],
                model_services: vec![],
                compute: vec![],
                tiers: Default::default(),
                read_write: false,
            });
        }
        if page.len() < STORAGE_MAX_RECORD_PAGE {
            break;
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |time| time.as_secs_f64());
    let inventory = match registered::project(config, native_nodes, vec![], now) {
        Ok(inventory) => inventory,
        Err(_) => return invalid_registration(),
    };
    let needle = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let mut rows = Vec::new();
    let mut add = |id: &str, name: &str, kind: &str, location: Option<&str>| {
        if [id, name, kind, location.unwrap_or("")]
            .iter()
            .any(|value| value.to_lowercase().contains(&needle))
        {
            rows.push(json!({"id": id, "name": name, "kind": kind, "node": location}));
        }
    };
    for node in &inventory.nodes {
        add(node.id.as_str(), &node.name, "node", None);
        for resource in &node.resources {
            add(
                resource.id.as_str(),
                &resource.name,
                resource.kind.as_str(),
                Some(&node.name),
            );
        }
    }
    for workspace in &inventory.workspaces {
        add(workspace.id.as_str(), &workspace.name, "workspace", None);
    }
    for service in &inventory.services {
        add(
            service.id.as_str(),
            service.id.as_str(),
            "service",
            Some(service.node_id.as_str()),
        );
    }
    ToolRun::Finished {
        output: json!({"evidence": "registered_resources", "resources": rows}).to_string(),
        is_error: false,
    }
}
