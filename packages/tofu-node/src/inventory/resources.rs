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
    let gui = permissions.allows("gui");
    let browser_cdp = crate::commands::browser::chromium_available();
    let displays = if gui {
        crate::commands::gui::probe_displays()
    } else {
        Vec::new()
    };
    let mut out = json!({
        "browser": browser_cdp && permissions.allows("exec"),
        "browser_cdp": browser_cdp,
        "desktop": gui,
        "terminal": permissions.allows("exec"),
        "gui": gui,
        "skydive": {
            "supported": gui,
            "protocol_version": 2,
            "transports": ["ws", "poll"],
            "burst": gui,
            "stream": gui,
            "ax_tree": gui,
            "overlay": gui,
            "esc_abort": gui,
        },
    });
    if !displays.is_empty() {
        out["displays"] = Value::Array(displays);
    }
    out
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
        if crate::commands::browser::chromium_available() {
            caps.push("browser.control".into());
        }
    }
    if permissions.allows("gui") {
        caps.push("workspace.gui".into());
        caps.push("interaction.skydive".into());
    }
    if permissions.allows("egress") {
        caps.push("network.service_relay".into());
    }
    if has_models {
        caps.push("model.serve".into());
    }
    caps
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-node-res-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn share_id_and_sanitize_id_normalize_and_bound_length() {
        assert_eq!(share_id("node/a", "my repo @ v1"), "node-a.my-repo---v1");
        assert_eq!(sanitize_id(""), "root");
        assert_eq!(sanitize_id("ok_id-1.2"), "ok_id-1.2");
        let long = "a".repeat(200);
        let truncated = sanitize_id(&long);
        assert_eq!(truncated.len(), 128);
        assert!(truncated.chars().all(|c| c == 'a'));
    }

    #[test]
    fn storage_facts_projects_roots_access_git_and_project_markers() {
        let base = temp_dir("storage");
        let rw_repo = base.join("rw-repo");
        fs::create_dir_all(rw_repo.join(".git")).unwrap();
        for marker in [
            "Cargo.toml",
            "pyproject.toml",
            "package.json",
            "go.mod",
            "pom.xml",
            "Dockerfile",
        ] {
            fs::write(rw_repo.join(marker), b"").unwrap();
        }
        let plain_dir = base.join("plain");
        fs::create_dir_all(&plain_dir).unwrap();
        let missing_dir = base.join("does-not-exist");

        let share_roots = vec![
            json!({"name": "rw-repo", "path": rw_repo.to_string_lossy()}),
            json!({
                "name": "",
                "path": plain_dir.to_string_lossy(),
                "read_only": true,
                "filesystem_id": "custom-fs-1"
            }),
            json!({"name": "missing", "path": missing_dir.to_string_lossy()}),
            json!({"name": "ignored-without-path"}),
        ];

        let facts = storage_facts("node-1", &share_roots, true);
        let roots = facts["roots"].as_array().unwrap();
        assert_eq!(roots.len(), 3);

        assert_eq!(roots[0]["id"], "node-1.rw-repo");
        assert_eq!(roots[0]["name"], "rw-repo");
        assert_eq!(roots[0]["access"], "read_write");
        assert_eq!(roots[0]["git_workspace"], true);
        assert_eq!(
            roots[0]["project_types"],
            json!(["rust", "python", "node", "go", "java", "docker"])
        );
        #[cfg(unix)]
        assert!(
            roots[0]["filesystem_id"]
                .as_str()
                .unwrap()
                .starts_with("node-1:dev-"),
            "expected unix device filesystem_id, got {}",
            roots[0]["filesystem_id"]
        );

        // Empty name falls back to path; explicit read_only and filesystem_id are preserved.
        assert_eq!(roots[1]["name"], plain_dir.to_string_lossy().as_ref());
        assert_eq!(roots[1]["access"], "read_only");
        assert_eq!(roots[1]["filesystem_id"], "custom-fs-1");
        assert_eq!(roots[1]["git_workspace"], false);
        assert!(roots[1].get("project_types").is_none());

        // Missing path falls back to sanitized path filesystem_id.
        assert_eq!(
            roots[2]["filesystem_id"],
            format!("node-1:{}", sanitize_id(&missing_dir.to_string_lossy()))
        );
        assert_eq!(roots[2]["git_workspace"], false);
        assert!(roots[2].get("project_types").is_none());

        // Global writable=false forces every root to read_only.
        let ro_facts = storage_facts("node-1", &share_roots, false);
        for root in ro_facts["roots"].as_array().unwrap() {
            assert_eq!(root["access"], "read_only");
        }

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn declared_models_and_services_strip_credentials_and_enforce_defaults() {
        let cfg: crate::config::Config = serde_json::from_value(json!({
            "resource_fabric": {
                "model_services": [
                    {
                        "service_id": "vllm-main",
                        "name": "Local vLLM",
                        "endpoint_ref": "http://127.0.0.1:8000/v1",
                        "models": ["qwen-72b", 42, "llama-8b"],
                        "context_limit": 65536,
                        "authorization": "none",
                        "api_key": "sk-must-not-leak"
                    },
                    {
                        "service_id": "cred-leak",
                        "resource_id": "custom/res",
                        "protocol": "ollama",
                        "endpoint_ref": "http://user:secret@127.0.0.1:11434",
                        "models": []
                    },
                    {"name": "missing-service-id"}
                ],
                "services": [
                    {
                        "service_id": "api",
                        "endpoint_ref": "http://127.0.0.1:9000",
                        "environment": "production",
                        "workspace_id": "ws-1",
                        "revision": "abc123"
                    },
                    {
                        "service_id": "bad-env",
                        "name": "Bad Env Svc",
                        "endpoint_ref": "http://127.0.0.1:9001",
                        "protocol": "grpc",
                        "environment": "staging"
                    },
                    {
                        "service_id": "secret-url",
                        "endpoint_ref": "http://admin:pw@127.0.0.1:9002"
                    },
                    {"service_id": "no-endpoint"},
                    {"endpoint_ref": "http://127.0.0.1:9003"}
                ]
            }
        }))
        .unwrap();

        let models = declared_models(&cfg, "node-a");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["resource_id"], "node-a.vllm-main");
        assert_eq!(models[0]["protocol"], "openai");
        assert_eq!(models[0]["endpoint_ref"], "http://127.0.0.1:8000/v1");
        assert_eq!(models[0]["models"], json!(["qwen-72b", "llama-8b"]));
        assert_eq!(models[0]["context_limit"], 65536);
        assert_eq!(models[0]["authorization"], "required");
        assert!(models[0].get("api_key").is_none());

        assert_eq!(models[1]["resource_id"], "custom-res");
        assert_eq!(models[1]["protocol"], "ollama");
        assert!(
            models[1].get("endpoint_ref").is_none(),
            "credential-bearing endpoint_ref must be stripped"
        );
        assert!(models[1].get("models").is_none());
        assert_eq!(models[1]["authorization"], "required");

        let services = declared_services(&cfg);
        assert_eq!(services.len(), 2);
        assert_eq!(services[0]["service_id"], "api");
        assert_eq!(services[0]["name"], "api");
        assert_eq!(services[0]["protocol"], "http");
        assert_eq!(services[0]["environment"], "production");
        assert_eq!(services[0]["workspace_id"], "ws-1");
        assert_eq!(services[0]["revision"], "abc123");

        assert_eq!(services[1]["service_id"], "bad-env");
        assert_eq!(services[1]["name"], "Bad Env Svc");
        assert_eq!(services[1]["protocol"], "grpc");
        assert_eq!(services[1]["environment"], "development");
    }

    #[test]
    fn interaction_facts_and_declared_capabilities_reflect_permission_tiers() {
        let safe = Permissions::safe_default();
        let safe_inter = interaction_facts(&safe);
        assert_eq!(safe_inter["browser"], false);
        assert_eq!(safe_inter["desktop"], false);
        assert_eq!(safe_inter["terminal"], false);
        assert_eq!(safe_inter["gui"], false);
        assert_eq!(safe_inter["skydive"]["supported"], false);
        assert_eq!(
            declared_capabilities(&safe, false),
            vec!["workspace.read", "workspace.search", "workspace.advertise"]
        );

        let full = Permissions::from_tiers(&["write", "exec", "gui", "egress"]);
        let full_inter = interaction_facts(&full);
        let has_cdp = crate::commands::browser::chromium_available();
        assert_eq!(full_inter["browser"], has_cdp);
        assert_eq!(full_inter["browser_cdp"], has_cdp);
        assert_eq!(full_inter["desktop"], true);
        assert_eq!(full_inter["terminal"], true);
        assert_eq!(full_inter["gui"], true);
        assert_eq!(full_inter["skydive"]["supported"], true);
        assert_eq!(full_inter["skydive"]["burst"], true);
        assert_eq!(full_inter["skydive"]["esc_abort"], true);

        let caps = declared_capabilities(&full, true);
        assert!(caps.contains(&"workspace.gui".to_string()));
        assert!(caps.contains(&"interaction.skydive".to_string()));
        assert!(caps.contains(&"network.service_relay".to_string()));
        assert!(caps.contains(&"model.serve".to_string()));
        assert_eq!(caps.contains(&"browser.control".to_string()), has_cdp);
    }
}
