//! Catalog projections and generations of the bridge (`MCPBridge`'s catalog
//! reads in `packages/tofu-mcp/src`).
//!
//! The model-visible projection is the enabled rows of the tool index sorted
//! by namespaced name; the generation (`State::generation`) advances on every
//! change of it. Python caches each projection per generation; here they are
//! derived under one lock, and the binding (`packages/tofu-mcp/src`) keeps the
//! per-generation objects (`catalog.projection` / `catalog.frozen_defs` answer
//! only the generation when the caller's is current).

use super::{disabled_tools, Bridge, State};
use crate::errors::CallError;
use crate::tool_search::{catalog_search_text_by_name, catalog_snapshot_fingerprint};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// `catalog_snapshot_row`: one public snapshot row of a catalog row.
pub fn catalog_snapshot_row(row: &Value) -> Value {
    let text = |key: &str| {
        row.get(key)
            .filter(|v| crate::pyos::truthy(Some(v)))
            .map_or(String::new(), crate::pyos::py_str)
    };
    let dict = |key: &str| {
        row.get(key)
            .and_then(Value::as_object)
            .cloned()
            .map_or(json!({}), Value::Object)
    };
    json!({
        "server_id": row["server_name"],
        "server_name": row["server_name"],
        "tool_name": row["tool_name"],
        "namespaced_name": row["namespaced_name"],
        "description": row.get("description").cloned().unwrap_or(json!("")),
        "openai_def": row["openai_def"],
        "read_only_hint": crate::pyos::truthy(row.get("read_only_hint")),
        "annotations": dict("annotations"),
        "output_schema": dict("output_schema"),
        "meta": dict("meta"),
        "schema_hash": text("schema_hash"),
        "catalog_version": text("catalog_version"),
    })
}

/// `_tool_catalog_rows_locked`: enabled rows sorted by namespaced name.
fn catalog_rows(state: &State) -> Vec<Value> {
    state
        .tool_index
        .values()
        .filter(|info| {
            !disabled_tools(
                &state.configs,
                info["server_name"].as_str().unwrap_or_default(),
            )
            .contains(info["tool_name"].as_str().unwrap_or_default())
        })
        .cloned()
        .collect()
}

impl Bridge {
    /// `get_enabled_tool_summary`: per-server counts of model-visible tools.
    pub fn get_enabled_tool_summary(&self) -> Value {
        let state = self.lock();
        Self::enabled_tool_summary(&state, |_| true)
    }

    fn enabled_tool_summary(state: &State, include_server: impl Fn(&str) -> bool) -> Value {
        let mut counts: BTreeMap<&str, u64> = state
            .servers
            .keys()
            .map(String::as_str)
            .filter(|name| include_server(name))
            .map(|name| (name, 0))
            .collect();
        for info in state.tool_index.values() {
            let server = info["server_name"].as_str().unwrap_or_default();
            let Some(count) = counts.get_mut(server) else {
                continue;
            };
            if !disabled_tools(&state.configs, server)
                .contains(info["tool_name"].as_str().unwrap_or_default())
            {
                *count += 1;
            }
        }
        let servers: Vec<Value> = counts
            .iter()
            .filter(|(_, count)| **count > 0)
            .map(|(name, count)| json!({"name": name, "count": count}))
            .collect();
        let total: u64 = counts.values().sum();
        json!({"servers": servers, "total": total})
    }

    /// Cached Settings status and its compact tool count in the same generation.
    pub(crate) fn settings_snapshot(&self) -> Value {
        let state = self.lock();
        let servers: Map<_, _> = Self::server_rows(&state, true)
            .into_iter()
            .filter_map(|row| {
                let name = row["name"].as_str()?.to_owned();
                Some((name, row))
            })
            .collect();
        let summary = Self::enabled_tool_summary(&state, |name| servers.contains_key(name));
        let now = self.wall();
        let breaker: Map<_, _> = state
            .breaker
            .iter()
            .map(|(name, &(failures, next))| {
                (name.clone(), Self::breaker_view(failures, next, now))
            })
            .collect();
        json!({
            "servers": servers,
            "breaker": breaker,
            "cred_health": state.credentials.cached_health(),
            "tool_summary": summary,
        })
    }

    /// `get_frozen_openai_tool_defs`: the generation and its definitions.
    pub fn get_frozen_openai_tool_defs(&self) -> (u64, Vec<Value>) {
        let state = self.lock();
        let defs = catalog_rows(&state)
            .into_iter()
            .map(|row| row["openai_def"].clone())
            .collect();
        (state.generation, defs)
    }

    /// `get_tool_catalog_snapshot`.
    pub fn get_tool_catalog_snapshot(&self) -> Vec<Value> {
        catalog_rows(&self.lock())
            .iter()
            .map(catalog_snapshot_row)
            .collect()
    }

    /// Existing discovery output, including catalog-preserving idle parking.
    pub(crate) fn live_tool_catalog_snapshot(&self) -> Option<Vec<Value>> {
        let state = self.lock();
        if !state.started || state.servers.is_empty() {
            return None;
        }
        Some(
            catalog_rows(&state)
                .iter()
                .map(catalog_snapshot_row)
                .collect(),
        )
    }

    /// The management projection includes disabled rows and servers with zero tools.
    pub(crate) fn live_tool_inventory(&self) -> Option<Value> {
        let state = self.lock();
        if !state.started {
            return None;
        }
        let servers: BTreeMap<_, _> = state
            .servers
            .iter()
            .filter(|(_, handle)| {
                handle
                    .session
                    .as_ref()
                    .is_none_or(|session| !session.is_transport_closed())
            })
            .map(|(name, _)| (name.as_str(), disabled_tools(&state.configs, name)))
            .collect();
        let tools: Vec<_> = state
            .tool_index
            .values()
            .filter_map(|row| {
                let server = row["server_name"].as_str()?;
                let name = row["tool_name"].as_str()?;
                let disabled = servers.get(server)?;
                Some(json!({
                    "server": server,
                    "name": name,
                    "namespaced_name": row["namespaced_name"],
                    "description": row["description"],
                    "input_schema": row["input_schema"],
                    "enabled": !disabled.contains(name),
                }))
            })
            .collect();
        Some(json!({"tools": tools, "servers_connected": servers.len()}))
    }

    /// `get_tool_catalog_projection`: the internal rows and their fingerprint.
    pub fn get_tool_catalog_projection(&self) -> (String, Vec<Value>) {
        let rows = catalog_rows(&self.lock());
        (catalog_snapshot_fingerprint(&rows), rows)
    }

    /// `get_tool_catalog_search_text_projection`.
    pub fn get_tool_catalog_search_text_projection(&self) -> Map<String, Value> {
        catalog_search_text_by_name(&catalog_rows(&self.lock()))
    }

    /// `is_mcp_tool`: any discovered tool, disabled included.
    pub fn is_mcp_tool(&self, name: &str) -> bool {
        self.lock().tool_index.contains_key(name)
    }

    /// `server_count`, `tool_count` and `connected`.
    pub fn catalog_counts(&self) -> Value {
        let state = self.lock();
        json!({
            "server_count": state.servers.len(),
            "tool_count": state.tool_index.len(),
            "connected": state.started && !state.servers.is_empty(),
        })
    }

    /// The `catalog.*` host methods over this bridge.
    pub async fn catalog_host_call(
        &self,
        method: &str,
        params: &Value,
    ) -> Result<Value, CallError> {
        let known = params.get("known").and_then(Value::as_u64);
        match method {
            "catalog.enabled_tool_summary" => Ok(self.get_enabled_tool_summary()),
            "catalog.frozen_defs" => {
                let (generation, defs) = self.get_frozen_openai_tool_defs();
                Ok(if known == Some(generation) {
                    json!({"generation": generation})
                } else {
                    json!({"generation": generation, "defs": defs})
                })
            }
            "catalog.snapshot" => Ok(Value::Array(self.get_tool_catalog_snapshot())),
            "catalog.projection" => {
                let (generation, rows) = {
                    let state = self.lock();
                    (state.generation, catalog_rows(&state))
                };
                if known == Some(generation) {
                    return Ok(json!({"generation": generation}));
                }
                Ok(json!({
                    "generation": generation,
                    "fingerprint": catalog_snapshot_fingerprint(&rows),
                    "search_text": catalog_search_text_by_name(&rows),
                    "rows": rows,
                }))
            }
            "catalog.search_text" => Ok(Value::Object(
                self.get_tool_catalog_search_text_projection(),
            )),
            "catalog.is_mcp_tool" => Ok(json!(self.is_mcp_tool(
                params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            ))),
            "catalog.counts" => Ok(self.catalog_counts()),
            "catalog.generations" => Ok(json!({
                "generation": self.tool_catalog_generation(),
                "servers": self.server_catalog_generations(),
            })),
            _ => Err(CallError::Invalid(format!("unknown host method {method}"))),
        }
    }
}
