//! Authorized local roots, declared model/project services and interaction surfaces.
//!
//! Strictly bounded to explicitly registered `share_roots` and node-local
//! `resource_fabric` declarations. Never reads API keys, credentials or
//! unregistered directories.

use crate::permissions::Permissions;
use serde_json::{json, Map, Value};
use std::path::Path;

pub(crate) fn share_id(node: &str, name: &str) -> String {
    sanitize_id(&format!("{node}.{name}"))
}

fn sanitize_id(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if out.is_empty() {
        out = "root".into();
    }
    crate::util::truncate_chars(&out, 128)
}

#[cfg(unix)]
fn filesystem_id_for(agent_id: &str, path: &Path, explicit: Option<&str>) -> String {
    if let Some(id) = explicit.filter(|s| !s.is_empty()) {
        return crate::util::truncate_chars(id, 128);
    }
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = std::fs::metadata(path) {
        return format!("{agent_id}:dev-{}", meta.dev());
    }
    format!("{agent_id}:{}", sanitize_id(&path.to_string_lossy()))
}

#[cfg(not(unix))]
fn filesystem_id_for(agent_id: &str, path: &Path, explicit: Option<&str>) -> String {
    if let Some(id) = explicit.filter(|s| !s.is_empty()) {
        return crate::util::truncate_chars(id, 128);
    }
    format!("{agent_id}:{}", sanitize_id(&path.to_string_lossy()))
}

fn detect_project_types(root: &Path) -> Vec<String> {
    let markers = [
        ("Cargo.toml", "rust"),
        ("pyproject.toml", "python"),
        ("package.json", "node"),
        ("go.mod", "go"),
        ("pom.xml", "java"),
        ("Dockerfile", "docker"),
    ];
    markers
        .iter()
        .filter(|(file, _)| root.join(file).is_file())
        .map(|(_, kind)| (*kind).to_string())
        .collect()
}

/// Build `StorageFacts` from authorized `share_roots` only.
pub fn storage_facts(agent_id: &str, share_roots: &[Value], writable: bool) -> Value {
    let (disk_total_gib, disk_free_gib) = super::hardware::disk_gib();
    let mut roots = Vec::new();
    for entry in share_roots {
        let Some(path_str) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(path_str);
        let explicit_fs = entry.get("filesystem_id").and_then(Value::as_str);
        let root_path = Path::new(path_str);
        let fs_id = filesystem_id_for(agent_id, root_path, explicit_fs);
        let read_only = entry
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || !writable;
        let id = share_id(agent_id, name);
        let mut obj = Map::new();
        obj.insert("id".into(), json!(id));
        obj.insert("name".into(), json!(crate::util::truncate_chars(name, 128)));
        obj.insert("path".into(), json!(path_str));
        obj.insert(
            "access".into(),
            json!(if read_only { "read_only" } else { "read_write" }),
        );
        obj.insert("filesystem_id".into(), json!(fs_id));
        obj.insert(
            "git_workspace".into(),
            json!(root_path.join(".git").exists()),
        );
        let types = detect_project_types(root_path);
        if !types.is_empty() {
            obj.insert("project_types".into(), json!(types));
        }
        roots.push(Value::Object(obj));
    }
    let mut storage = Map::new();
    if let Some(total) = disk_total_gib {
        storage.insert("disk_total_gib".into(), json!(total));
    }
    if let Some(free) = disk_free_gib {
        storage.insert("disk_free_gib".into(), json!(free));
    }
    storage.insert("roots".into(), Value::Array(roots));
    Value::Object(storage)
}

/// Explicitly declared local model services from node config.
/// Always forces `authorization: "required"` and omits any secret fields.
pub(super) fn declared_models(cfg: &crate::config::Config, agent_id: &str) -> Vec<Value> {
    let Some(items) = cfg
        .get("resource_fabric")
        .and_then(|rf| rf.get("model_services"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(service_id) = item.get("service_id").and_then(Value::as_str) else {
            continue;
        };
        let protocol = item
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("openai");
        let resource_id = item
            .get("resource_id")
            .and_then(Value::as_str)
            .map(sanitize_id)
            .unwrap_or_else(|| sanitize_id(&format!("{agent_id}.{service_id}")));
        let mut obj = Map::new();
        obj.insert("resource_id".into(), json!(resource_id));
        obj.insert("service_id".into(), json!(service_id));
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            obj.insert("name".into(), json!(crate::util::truncate_chars(name, 128)));
        }
        obj.insert("protocol".into(), json!(protocol));
        if let Some(endpoint) = item.get("endpoint_ref").and_then(Value::as_str) {
            // Never forward embedded credentials in URL userinfo.
            if !endpoint.contains('@') {
                obj.insert("endpoint_ref".into(), json!(endpoint));
            }
        }
        if let Some(models) = item.get("models").and_then(Value::as_array) {
            let clean: Vec<Value> = models
                .iter()
                .filter_map(Value::as_str)
                .map(|m| json!(m))
                .collect();
            if !clean.is_empty() {
                obj.insert("models".into(), Value::Array(clean));
            }
        }
        if let Some(limit) = item.get("context_limit").and_then(Value::as_u64) {
            obj.insert("context_limit".into(), json!(limit));
        }
        obj.insert("authorization".into(), json!("required"));
        out.push(Value::Object(obj));
    }
    out
}

/// Explicitly declared local model service endpoint URLs that the node is
/// permitted to forward under `target == "node_service"`.
pub fn allowed_declared_model_endpoints() -> Vec<String> {
    let cfg = crate::config::load();
    let Some(items) = cfg
        .get("resource_fabric")
        .and_then(|rf| rf.get("model_services"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let enabled = item.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            if !enabled {
                return None;
            }
            item.get("endpoint_ref")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && !s.contains('@'))
                .map(str::to_string)
        })
        .collect()
}

/// Explicitly declared project/API services from node config.
pub(super) fn declared_services(cfg: &crate::config::Config) -> Vec<Value> {
    let Some(items) = cfg
        .get("resource_fabric")
        .and_then(|rf| rf.get("services"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(service_id) = item.get("service_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(endpoint_ref) = item.get("endpoint_ref").and_then(Value::as_str) else {
            continue;
        };
        if endpoint_ref.contains('@') {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(service_id);
        let protocol = item
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("http");
        let environment = item
            .get("environment")
            .and_then(Value::as_str)
            .filter(|e| matches!(*e, "development" | "test" | "production"))
            .unwrap_or("development");
        let mut obj = Map::new();
        obj.insert("service_id".into(), json!(service_id));
        obj.insert("name".into(), json!(name));
        obj.insert("endpoint_ref".into(), json!(endpoint_ref));
        obj.insert("protocol".into(), json!(protocol));
        obj.insert("environment".into(), json!(environment));
        if let Some(ws) = item.get("workspace_id").and_then(Value::as_str) {
            obj.insert("workspace_id".into(), json!(ws));
        }
        if let Some(rev) = item.get("revision").and_then(Value::as_str) {
            obj.insert("revision".into(), json!(rev));
        }
        out.push(Value::Object(obj));
    }
    out
}

pub fn interaction_facts(permissions: &Permissions) -> Value {
    json!({
        "browser": false,
        "desktop": permissions.allows("gui"),
        "terminal": permissions.allows("exec"),
        "gui": permissions.allows("gui"),
    })
}

pub fn declared_capabilities(permissions: &Permissions, has_models: bool) -> Vec<String> {
    let mut caps = vec![
        "workspace.read".to_string(),
        "workspace.search".to_string(),
        "workspace.advertise".to_string(),
    ];
    if permissions.allows("write") {
        caps.push("workspace.write".into());
    }
    if permissions.allows("exec") {
        caps.push("workspace.exec".into());
        caps.push("workspace.test".into());
        caps.push("workspace.stream".into());
        caps.push("workspace.trace".into());
        caps.push("compute.execute".into());
    }
    if permissions.allows("gui") {
        caps.push("workspace.gui".into());
    }
    if permissions.allows("egress") {
        caps.push("network.service_relay".into());
    }
    if has_models {
        caps.push("model.serve".into());
    }
    caps
}
