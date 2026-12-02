//! MCP exposure policy and direct-wire tool retention.
//!
//! Mirrors `lib/tools/mcp_exposure.py` and `lib/tools/direct_wire.py`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::contracts::tool_schema_name;

pub const MCP_TOOL_PREFIX: &str = "mcp__";

pub fn is_mcp_tool_name(name: &Value) -> bool {
    name.as_str()
        .is_some_and(|s| s.starts_with(MCP_TOOL_PREFIX))
}

pub fn is_mcp_tool_name_str(name: &str) -> bool {
    name.starts_with(MCP_TOOL_PREFIX)
}

pub fn without_mcp_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter(|tool| !is_mcp_tool_name_str(&tool_schema_name(tool)))
        .cloned()
        .collect()
}

pub fn without_mcp_names(names: &[Value]) -> Vec<Value> {
    names
        .iter()
        .filter(|name| !is_mcp_tool_name(name))
        .cloned()
        .collect()
}

pub fn withholds_mcp_tools(authority: &[Value], visible: &[Value]) -> bool {
    let shown: HashSet<String> = visible.iter().map(tool_schema_name).collect();
    authority.iter().any(|tool| {
        let name = tool_schema_name(tool);
        is_mcp_tool_name_str(&name) && !shown.contains(&name)
    })
}

pub fn declared_direct_names(declared: &Value) -> HashSet<String> {
    let Some(arr) = declared.as_array() else {
        return HashSet::new();
    };
    arr.iter()
        .filter_map(|item| item.as_str().filter(|s| !s.is_empty()).map(String::from))
        .collect()
}

pub fn live_direct_names(authority_catalog: &[Value], declared: &Value) -> HashSet<String> {
    let dec = declared_direct_names(declared);
    let live: HashSet<String> = authority_catalog
        .iter()
        .map(tool_schema_name)
        .filter(|n| !n.is_empty())
        .collect();
    dec.intersection(&live).cloned().collect()
}

pub fn preserve_direct_wire_tools(
    tools: &[Value],
    authority_catalog: &[Value],
    declared: &Value,
) -> Vec<Value> {
    let protected = declared_direct_names(declared);
    // Build current in catalog order (later duplicate overwrites value like Python dict comprehension)
    let mut current_map: HashMap<String, Value> = HashMap::new();
    let mut current_order: Vec<String> = Vec::new();
    for tool in authority_catalog {
        let name = tool_schema_name(tool);
        if protected.contains(&name) {
            if !current_map.contains_key(&name) {
                current_order.push(name.clone());
            }
            current_map.insert(name, tool.clone());
        }
    }

    let mut visible = Vec::with_capacity(tools.len() + current_order.len());
    let mut seen: HashSet<String> = HashSet::new();
    for tool in tools {
        let name = tool_schema_name(tool);
        if !protected.contains(&name) {
            visible.push(tool.clone());
        } else if let Some(live_tool) = current_map.get(&name) {
            if seen.insert(name) {
                visible.push(live_tool.clone());
            }
        }
    }
    for name in current_order {
        if !seen.contains(&name) {
            if let Some(live_tool) = current_map.get(&name) {
                visible.push(live_tool.clone());
            }
        }
    }
    visible
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn filters_mcp_and_preserves_direct_wire() {
        let authority = vec![
            json!({"type": "function", "function": {"name": "read_files"}}),
            json!({"type": "function", "function": {"name": "mcp__demo__ping"}}),
            json!({"type": "function", "function": {"name": "poll", "v": 2}}),
        ];
        let visible = without_mcp_tools(&authority);
        assert_eq!(visible.len(), 2);
        assert!(withholds_mcp_tools(&authority, &visible));

        let preserved = preserve_direct_wire_tools(
            &[json!({"type": "function", "function": {"name": "poll", "v": 1}})],
            &authority,
            &json!(["poll", "revoked_tool"]),
        );
        assert_eq!(preserved.len(), 1);
        assert_eq!(preserved[0]["function"]["v"], 2);
    }
}
