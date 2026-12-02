//! Pure-Rust core for `lib/desktop/fabric.py`.

use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};

use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_fabric_sanitize_id",
    "desktop_fabric_empty_config",
    "desktop_fabric_normalize_config",
    "desktop_fabric_build_owner_projection",
    "desktop_fabric_check_reachability",
    "desktop_fabric_compact_summary",
];

const CONFIG_LIST_KEYS: &[&str] = &[
    "home_roots",
    "ssh_hosts",
    "service_nodes",
    "grants",
    "workspaces",
    "services",
    "network_exports",
    "task_network_grants",
    "ssh_manifests",
];

fn sanitize_id(raw: &str, fallback: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed: String = mapped
        .trim_matches(|c| c == '.' || c == '-')
        .chars()
        .take(128)
        .collect();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
}

fn empty_owner_config() -> Map<String, Value> {
    let mut m = Map::new();
    for &k in CONFIG_LIST_KEYS {
        m.insert(k.to_string(), Value::Array(Vec::new()));
    }
    m
}

fn normalize_owner_config(raw: &Value) -> Map<String, Value> {
    let mut base = empty_owner_config();
    if let Some(obj) = raw.as_object() {
        for &k in CONFIG_LIST_KEYS {
            if let Some(arr) = obj.get(k).and_then(Value::as_array) {
                base.insert(k.to_string(), Value::Array(arr.clone()));
            }
        }
    }
    base
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

fn val_py_display(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_fabric_sanitize_id" => {
            let raw = val_str(payload.get("raw"));
            let fallback = payload
                .get("fallback")
                .and_then(Value::as_str)
                .unwrap_or("item");
            Ok(Value::String(sanitize_id(&raw, fallback)))
        }
        "desktop_fabric_empty_config" => Ok(Value::Object(empty_owner_config())),
        "desktop_fabric_normalize_config" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            Ok(Value::Object(normalize_owner_config(raw)))
        }
        "desktop_fabric_build_owner_projection" => build_owner_projection(payload),
        "desktop_fabric_check_reachability" => check_reachability(payload),
        "desktop_fabric_compact_summary" => compact_summary(payload),
        _ => Err(OpsError::value_error(format!("unknown fabric op: {op}"))),
    }
}

fn build_owner_projection(payload: &Value) -> OpsResult<Value> {
    let config = normalize_owner_config(payload.get("config").unwrap_or(&Value::Null));
    let agents = payload
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let live_observations = payload
        .get("live_observations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let routing_connections = payload
        .get("routing_connections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let home_name = payload
        .get("home_name")
        .and_then(Value::as_str)
        .unwrap_or("ToFu Home");

    let mut native_nodes: Vec<Value> = Vec::new();
    let mut manifests: Vec<Value> = Vec::new();
    let mut manifest_node_ids: HashSet<String> = HashSet::new();
    let mut network_observations: Vec<Value> = Vec::new();

    for agent in &agents {
        let Some(aobj) = agent.as_object() else {
            continue;
        };
        let agent_id = sanitize_id(&val_str(aobj.get("agent_id")), "");
        if agent_id.is_empty() {
            continue;
        }
        let caps = aobj
            .get("capabilities")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut tiers: Vec<String> = Vec::new();
        for k in ["exec", "gui", "read", "write"] {
            if caps.get(k).and_then(Value::as_bool) == Some(true) {
                tiers.push(k.to_string());
            }
        }
        if tiers.is_empty() {
            tiers.push("read".to_string());
        }
        let write_cap = is_truthy(caps.get("write"));
        let mut roots: Vec<Value> = Vec::new();
        if let Some(sr) = aobj.get("share_roots").and_then(Value::as_array) {
            for (idx, root) in sr.iter().enumerate() {
                if let Some(robj) = root.as_object() {
                    if is_truthy(robj.get("path")) {
                        let raw_name = val_str(robj.get("name"));
                        let rname = if raw_name.is_empty() {
                            format!("root-{idx}")
                        } else {
                            raw_name
                        };
                        let rname_clamped: String = rname.chars().take(128).collect();
                        let res_id = sanitize_id(
                            &format!("{agent_id}.{rname}"),
                            &format!("{agent_id}.root-{idx}"),
                        );
                        let read_only = match robj.get("read_only") {
                            Some(v) => is_truthy(Some(v)),
                            None => !write_cap,
                        };
                        let mut entry = Map::new();
                        entry.insert("resource_id".into(), Value::String(res_id));
                        entry.insert("name".into(), Value::String(rname_clamped));
                        entry.insert("path".into(), Value::String(val_str(robj.get("path"))));
                        if is_truthy(robj.get("filesystem_id")) {
                            entry.insert(
                                "filesystem_id".into(),
                                Value::String(val_str(robj.get("filesystem_id"))),
                            );
                        }
                        entry.insert("read_only".into(), Value::Bool(read_only));
                        entry.insert("capabilities".into(), Value::Array(Vec::new()));
                        roots.push(Value::Object(entry));
                    }
                }
            }
        }
        let mut labels_set = BTreeSet::new();
        let kind_str = val_str(aobj.get("kind"));
        labels_set.insert(if kind_str.is_empty() {
            "computer".to_string()
        } else {
            kind_str
        });
        if is_truthy(aobj.get("platform")) {
            labels_set.insert(val_str(aobj.get("platform")));
        }
        let raw_agent_name = val_str(aobj.get("name"));
        let node_name: String = if raw_agent_name.is_empty() {
            agent_id.clone()
        } else {
            raw_agent_name
        }
        .chars()
        .take(128)
        .collect();

        native_nodes.push(json!({
            "node_id": agent_id,
            "name": node_name,
            "online": is_truthy(aobj.get("online")),
            "labels": labels_set.into_iter().collect::<Vec<_>>(),
            "roots": roots,
            "model_services": [],
            "compute": [],
            "tiers": tiers,
            "read_write": write_cap,
        }));

        if let Some(manifest) = aobj.get("manifest").and_then(Value::as_object) {
            if manifest.get("schema").and_then(Value::as_str) == Some("tofu.node-manifest/v1") {
                if let Some(m_node) = manifest
                    .get("node")
                    .and_then(Value::as_object)
                    .and_then(|n| n.get("id"))
                    .and_then(Value::as_str)
                {
                    if m_node == agent_id && manifest_node_ids.insert(m_node.to_string()) {
                        manifests.push(Value::Object(manifest.clone()));
                    }
                }
            }
        }
        if let Some(obs_arr) = aobj.get("network_observations").and_then(Value::as_array) {
            for obs in obs_arr {
                if let Some(oobj) = obs.as_object() {
                    if oobj.get("source_node_id").and_then(Value::as_str) == Some(agent_id.as_str())
                    {
                        network_observations.push(obs.clone());
                    }
                }
            }
        }
    }

    if let Some(ssh_manifests) = config.get("ssh_manifests").and_then(Value::as_array) {
        for m in ssh_manifests {
            if let Some(mobj) = m.as_object() {
                if mobj.get("schema").and_then(Value::as_str) == Some("tofu.node-manifest/v1") {
                    if let Some(m_node) = mobj
                        .get("node")
                        .and_then(Value::as_object)
                        .and_then(|n| n.get("id"))
                        .and_then(Value::as_str)
                    {
                        if !m_node.is_empty() && manifest_node_ids.insert(m_node.to_string()) {
                            manifests.push(m.clone());
                        }
                    }
                }
            }
        }
    }

    network_observations.extend(live_observations);

    let mut home_models: Vec<Value> = Vec::new();
    let mut service_nodes_by_id: IndexMap<String, Map<String, Value>> = IndexMap::new();
    if let Some(snodes) = config.get("service_nodes").and_then(Value::as_array) {
        for n in snodes {
            if let Some(nobj) = n.as_object() {
                if is_truthy(nobj.get("node_id")) {
                    service_nodes_by_id.insert(val_str(nobj.get("node_id")), nobj.clone());
                }
            }
        }
    }
    let mut native_idx_by_id: IndexMap<String, usize> = IndexMap::new();
    for (idx, n) in native_nodes.iter().enumerate() {
        if let Some(id) = n.get("node_id").and_then(Value::as_str) {
            native_idx_by_id.insert(id.to_string(), idx);
        }
    }

    for conn in &routing_connections {
        let Some(cobj) = conn.as_object() else {
            continue;
        };
        let Some(loc) = cobj.get("location").and_then(Value::as_object) else {
            continue;
        };
        let target_node = sanitize_id(&val_str(loc.get("node_id")), "");
        let svc_id = sanitize_id(&val_str(loc.get("service_id")), "");
        if target_node.is_empty() || svc_id.is_empty() {
            continue;
        }
        let base_url = val_str(cobj.get("base_url"));
        let endpoint_ref = if !base_url.is_empty() {
            base_url
        } else {
            let cid = match cobj.get("connection_id") {
                Some(v) => val_py_display(Some(v)),
                None => svc_id.clone(),
            };
            format!("connection:{cid}")
        };
        let proto = val_str(cobj.get("protocol"));
        let protocol = if proto.is_empty() {
            "openai".to_string()
        } else {
            proto
        };
        let enabled = match cobj.get("enabled") {
            Some(v) => is_truthy(Some(v)),
            None => true,
        };
        let entry = json!({
            "service_id": svc_id,
            "resource_id": sanitize_id(&format!("{target_node}.{svc_id}"), "item"),
            "name": svc_id,
            "endpoint_ref": endpoint_ref,
            "protocols": [protocol],
            "models": [],
            "direct": loc.get("transport").and_then(Value::as_str) == Some("direct"),
            "health": if enabled { "healthy" } else { "offline" },
        });
        if target_node == "home" {
            home_models.push(entry);
        } else if let Some(&idx) = native_idx_by_id.get(&target_node) {
            if let Some(ms) = native_nodes[idx]
                .get_mut("model_services")
                .and_then(Value::as_array_mut)
            {
                ms.push(entry);
            }
        } else {
            let svc_node = service_nodes_by_id
                .entry(target_node.clone())
                .or_insert_with(|| {
                    let mut m = Map::new();
                    m.insert("node_id".into(), Value::String(target_node.clone()));
                    m.insert("name".into(), Value::String(target_node.clone()));
                    m.insert("labels".into(), json!(["model"]));
                    m.insert("health".into(), json!("healthy"));
                    m.insert("model_services".into(), Value::Array(Vec::new()));
                    m.insert("services".into(), Value::Array(Vec::new()));
                    m
                });
            let ms = svc_node
                .entry("model_services".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = ms.as_array_mut() {
                arr.push(entry);
            }
        }
    }

    let service_nodes: Vec<Value> = service_nodes_by_id
        .into_values()
        .map(Value::Object)
        .collect();

    Ok(json!({
        "home": {
            "node_id": "home",
            "name": home_name,
            "labels": ["home"],
            "roots": config.get("home_roots").cloned().unwrap_or_else(|| json!([])),
            "model_services": home_models,
            "grant_roots": true,
        },
        "native_nodes": native_nodes,
        "ssh_hosts": config.get("ssh_hosts").cloned().unwrap_or_else(|| json!([])),
        "service_nodes": service_nodes,
        "grants": config.get("grants").cloned().unwrap_or_else(|| json!([])),
        "workspaces": config.get("workspaces").cloned().unwrap_or_else(|| json!([])),
        "services": config.get("services").cloned().unwrap_or_else(|| json!([])),
        "manifests": manifests,
        "network_observations": network_observations,
        "network_exports": config.get("network_exports").cloned().unwrap_or_else(|| json!([])),
        "task_network_grants": config.get("task_network_grants").cloned().unwrap_or_else(|| json!([])),
    }))
}

fn check_reachability(payload: &Value) -> OpsResult<Value> {
    let inv = payload.get("inventory").unwrap_or(&Value::Null);
    let Some(loc) = payload.get("location").and_then(Value::as_object) else {
        return Ok(json!({ "reachable": true, "reason": Value::Null }));
    };
    let node_id = val_str(loc.get("node_id"));
    let service_id = val_str(loc.get("service_id"));
    let transport_raw = val_str(loc.get("transport"));
    let transport = if transport_raw.is_empty() {
        "direct".to_string()
    } else {
        transport_raw
    };
    let nodes = inv
        .get("nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let Some(node) = nodes
        .iter()
        .find(|n| n.get("id").and_then(Value::as_str) == Some(node_id.as_str()))
    else {
        return Ok(json!({
            "reachable": false,
            "reason": format!("node {node_id} is not registered in resource fabric"),
        }));
    };
    let resources = node
        .get("resources")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let Some(svc) = resources.iter().find(|r| {
        r.get("kind").and_then(Value::as_str) == Some("model_service")
            && r.get("model_service")
                .and_then(|ms| ms.get("service_id"))
                .and_then(Value::as_str)
                == Some(service_id.as_str())
    }) else {
        return Ok(json!({
            "reachable": false,
            "reason": format!("model service {service_id} not registered on {node_id}"),
        }));
    };
    let health = svc.get("health").and_then(Value::as_str);
    if !matches!(health, Some("healthy") | Some("degraded")) {
        return Ok(json!({
            "reachable": false,
            "reason": format!(
                "model service {service_id} is {}",
                val_py_display(svc.get("health"))
            ),
        }));
    }
    let usable_access: Vec<&Value> = node
        .get("access")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|p| {
            is_truthy(p.get("enabled"))
                && is_truthy(p.get("authorized"))
                && matches!(
                    p.get("health").and_then(Value::as_str),
                    Some("healthy") | Some("degraded")
                )
        })
        .collect();
    if transport == "direct" {
        if usable_access.iter().any(|p| {
            matches!(
                p.get("kind").and_then(Value::as_str),
                Some("service") | Some("local")
            )
        }) {
            return Ok(json!({ "reachable": true, "reason": Value::Null }));
        }
        return Ok(json!({
            "reachable": false,
            "reason": format!("model service {service_id} has no healthy direct service path"),
        }));
    }
    if usable_access.iter().any(|p| {
        matches!(
            p.get("kind").and_then(Value::as_str),
            Some("native") | Some("local")
        )
    }) {
        return Ok(json!({ "reachable": true, "reason": Value::Null }));
    }
    Ok(json!({
        "reachable": false,
        "reason": format!("node {node_id} has no usable native path for {service_id}"),
    }))
}

fn compact_summary(payload: &Value) -> OpsResult<Value> {
    let center = payload
        .get("resource_center")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let workspace_id = payload
        .get("workspace_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let nodes = center
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let workspaces = center
        .get("workspaces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let exports = center
        .get("network_exports")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if nodes.len() <= 1 && workspaces.is_empty() && exports.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let mut lines = vec![
        "\n - Resource Fabric topology (location-transparent execution; Home routes tools to authorized nodes):"
            .to_string(),
    ];
    if let Some(ws_id) = workspace_id {
        if let Some(ws) = workspaces
            .iter()
            .find(|w| w.get("id").and_then(Value::as_str) == Some(ws_id))
        {
            let binds: Vec<String> = ws
                .get("bindings")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .map(|b| {
                    format!(
                        "{}/ -> {} ({})",
                        val_py_display(b.get("alias")),
                        val_py_display(b.get("node_id")),
                        val_py_display(b.get("mode"))
                    )
                })
                .collect();
            lines.push(format!(
                "   Active distributed workspace {} ({}): {}",
                val_py_display(ws.get("name")),
                val_py_display(ws.get("id")),
                binds.join(", ")
            ));
        }
    }
    let mut sorted_nodes = nodes;
    sorted_nodes.sort_by_key(|a| val_str(a.get("id")));
    for node in &sorted_nodes {
        let status = if is_truthy(node.get("online")) {
            "online"
        } else {
            "offline"
        };
        let access: Vec<String> = node
            .get("access")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .map(|v| val_str(Some(v)))
            .collect();
        let mut parts = vec![format!(
            "{} ({}): {}, {}",
            val_py_display(node.get("name")),
            val_py_display(node.get("id")),
            status,
            access.join("/")
        )];
        let runtimes: Vec<String> = node
            .get("runtimes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .take(6)
            .map(|v| val_str(Some(v)))
            .collect();
        if !runtimes.is_empty() {
            parts.push(format!("runtimes: {}", runtimes.join(", ")));
        }
        let accs = node
            .get("compute")
            .and_then(|c| c.get("accelerators"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if !accs.is_empty() {
            let rendered: Vec<String> = accs
                .iter()
                .map(|a| {
                    let count = a
                        .get("count")
                        .map(|v| val_py_display(Some(v)))
                        .unwrap_or_else(|| "1".to_string());
                    let model = if is_truthy(a.get("model")) {
                        val_py_display(a.get("model"))
                    } else {
                        val_py_display(a.get("kind"))
                    };
                    format!("{count}x {model}")
                })
                .collect();
            parts.push(format!("accelerators: {}", rendered.join(", ")));
        }
        lines.push(format!("   {}", parts.join("; ")));
    }
    let authorized_exports: Vec<&Value> = exports
        .iter()
        .filter(|e| is_truthy(e.get("authorized")))
        .take(8)
        .collect();
    if !authorized_exports.is_empty() {
        let rendered: Vec<String> = authorized_exports
            .iter()
            .map(|e| {
                format!(
                    "{} via {} ({})",
                    val_py_display(e.get("target")),
                    val_py_display(e.get("provider_node_id")),
                    val_py_display(e.get("bridge_kind"))
                )
            })
            .collect();
        lines.push(format!(
            "   Authorized network relays: {}",
            rendered.join(", ")
        ));
    }
    Ok(Value::String(lines.join("\n")))
}
