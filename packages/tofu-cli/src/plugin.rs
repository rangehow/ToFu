//! `tofu plugin` CLI for pure-Rust declarative plugin manifests (`tofu-plugin.toml`).
//!
//! Subcommands:
//!   tofu plugin init <ID> [--dir <DIR>] [--name <NAME>] [--with-mcp] [--with-channel]
//!                         [--with-provider] [--with-skills] [--with-storage] [--with-ui]
//!   tofu plugin list [--project <DIR>] [--dir <DIR>] [--json]
//!   tofu plugin verify [PATH] [--json]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use tofu_contracts::plugin_manifest::{
    is_valid_slug, PluginChannelSection, PluginManifest, PluginMcpSection, PluginMetadata,
    PluginProviderSection, PluginSkillsSection, PluginStorageSection, PluginUiSection,
    PluginUiSlot, PLUGIN_API_VERSION_V1, PLUGIN_MANIFEST_FILENAME,
};
use tofu_manager::json::python_pretty;

fn print_usage() {
    println!(
        "Usage: tofu plugin <SUBCOMMAND> [OPTIONS]\n\n\
         Subcommands:\n\
           init <ID> [--dir <DIR>] [--name <NAME>] [--with-mcp] [--with-channel]\n\
                     [--with-provider] [--with-skills] [--with-storage] [--with-ui] [--json]\n\
           list [--project <DIR>] [--dir <DIR>] [--json]\n\
           verify [PATH] [--json]\n"
    );
}

pub fn discover_plugin_manifests(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for root in roots {
        let direct = root.join(PLUGIN_MANIFEST_FILENAME);
        if direct.is_file() {
            let canon = fs::canonicalize(&direct).unwrap_or(direct);
            if seen.insert(canon.clone()) {
                found.push(canon);
            }
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let candidate = entry.path().join(PLUGIN_MANIFEST_FILENAME);
            if candidate.is_file() {
                let canon = fs::canonicalize(&candidate).unwrap_or(candidate);
                if seen.insert(canon.clone()) {
                    found.push(canon);
                }
            }
        }
    }
    found.sort();
    found
}

pub fn verify_manifest_path(path: &Path) -> Result<(PathBuf, PluginManifest), Vec<String>> {
    let manifest_path = if path.is_dir() {
        path.join(PLUGIN_MANIFEST_FILENAME)
    } else {
        path.to_path_buf()
    };
    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| vec![format!("Failed reading {}: {e}", manifest_path.display())])?;
    let manifest: PluginManifest = toml::from_str(&text)
        .map_err(|e| vec![format!("Invalid TOML in {}: {e}", manifest_path.display())])?;
    manifest.validate()?;
    Ok((manifest_path, manifest))
}

pub fn run(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        print_usage();
        return 2;
    };
    if matches!(sub, "-h" | "--help" | "help") {
        print_usage();
        return 0;
    }

    let mut json_mode = false;
    let mut project_override: Option<PathBuf> = None;
    let mut dir_override: Option<PathBuf> = None;
    let mut display_name: Option<String> = None;
    let mut with_mcp = false;
    let mut with_channel = false;
    let mut with_provider = false;
    let mut with_skills = false;
    let mut with_storage = false;
    let mut with_ui = false;
    let mut positional: Vec<String> = Vec::new();

    let rest = &args[1..];
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "--json" => json_mode = true,
            "--project" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                project_override = Some(PathBuf::from(&rest[i]));
            }
            "--dir" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                dir_override = Some(PathBuf::from(&rest[i]));
            }
            "--name" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                display_name = Some(rest[i].clone());
            }
            "--with-mcp" => with_mcp = true,
            "--with-channel" => with_channel = true,
            "--with-provider" => with_provider = true,
            "--with-skills" => with_skills = true,
            "--with-storage" => with_storage = true,
            "--with-ui" => with_ui = true,
            other if !other.starts_with('-') => positional.push(other.to_owned()),
            other => {
                eprintln!("error: unknown option `{other}`");
                return 2;
            }
        }
        i += 1;
    }

    match sub {
        "init" => {
            let Some(id) = positional.first().cloned() else {
                eprintln!("error: plugin ID is required for `tofu plugin init <ID>`");
                return 2;
            };
            if !is_valid_slug(&id) {
                eprintln!(
                    "error: plugin id '{id}' must be 2..=64 lowercase alphanumeric/._- characters"
                );
                return 2;
            }
            let target_dir = dir_override.unwrap_or_else(|| {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(&id)
            });
            let manifest_path = target_dir.join(PLUGIN_MANIFEST_FILENAME);
            if manifest_path.exists() {
                eprintln!("error: {} already exists", manifest_path.display());
                return 1;
            }
            // Default to MCP + skills if no specific capability flag was passed.
            if !with_mcp
                && !with_channel
                && !with_provider
                && !with_skills
                && !with_storage
                && !with_ui
            {
                with_mcp = true;
                with_skills = true;
            }
            let name = display_name.unwrap_or_else(|| id.clone());
            let mut caps = Vec::new();
            if with_mcp {
                caps.push("mcp".into());
            }
            if with_channel {
                caps.push("channel".into());
            }
            if with_provider {
                caps.push("provider".into());
            }
            if with_skills {
                caps.push("skills".into());
            }
            if with_storage {
                caps.push("storage".into());
            }
            if with_ui {
                caps.push("ui".into());
            }

            let manifest = PluginManifest {
                plugin: PluginMetadata {
                    id: id.clone(),
                    name: name.clone(),
                    version: "0.1.0".into(),
                    api_version: PLUGIN_API_VERSION_V1,
                    description: Some(format!("Declarative ToFu plugin {name}")),
                    author: None,
                    license: Some("MIT".into()),
                    homepage: None,
                    capabilities: caps,
                },
                mcp: with_mcp.then(|| PluginMcpSection {
                    transport: "stdio".into(),
                    command: Some(format!("{id}-mcp")),
                    args: vec![],
                    url: None,
                    env: BTreeMap::new(),
                    tools_prefix: Some(id.replace('.', "_")),
                    scopes: vec!["mcp:serve".into()],
                }),
                channel: with_channel.then(|| PluginChannelSection {
                    protocol_version: 1,
                    adapter_id: id.replace('.', "-"),
                    command: Some(format!("{id}-channel")),
                    args: vec![],
                    webhook_path: None,
                    capabilities: vec!["text".into()],
                }),
                provider: with_provider.then(|| PluginProviderSection {
                    provider_id: id.replace('.', "-"),
                    protocol: "openai".into(),
                    base_url: Some("https://api.example.com/v1".into()),
                    auth_type: Some("api_key".into()),
                    models: vec!["example-model".into()],
                }),
                skills: with_skills.then(|| PluginSkillsSection {
                    paths: vec!["skills".into()],
                }),
                storage: with_storage.then(|| PluginStorageSection {
                    namespace: id.clone(),
                    version: 1,
                    manifest_path: None,
                    tables: vec!["rows".into()],
                    operations: vec!["get_row".into(), "list_rows".into(), "put_row".into()],
                }),
                ui: with_ui.then(|| PluginUiSection {
                    api_namespace: Some(id.replace('.', "-")),
                    slots: vec![PluginUiSlot {
                        slot: "page".into(),
                        id: format!("{}-main", id.replace('.', "-")),
                        title: name.clone(),
                        entry: "ui/entry.js".into(),
                        icon: None,
                        route: Some(format!("/plugins/{id}")),
                    }],
                }),
            };
            let toml_text = match toml::to_string_pretty(&manifest) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("error: failed serializing manifest: {e}");
                    return 1;
                }
            };
            if let Err(e) = fs::create_dir_all(&target_dir) {
                eprintln!("error: failed creating {}: {e}", target_dir.display());
                return 1;
            }
            if with_skills {
                let _ = fs::create_dir_all(target_dir.join("skills"));
            }
            if let Err(e) = fs::write(&manifest_path, toml_text) {
                eprintln!("error: failed writing {}: {e}", manifest_path.display());
                return 1;
            }
            if json_mode {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": true,
                        "id": id,
                        "path": manifest_path.display().to_string(),
                        "capabilities": manifest.effective_capabilities(),
                    }))
                );
            } else {
                println!("Initialized plugin `{id}` at {}", manifest_path.display());
            }
            0
        }
        "list" | "ls" => {
            let project = project_override.unwrap_or_else(|| crate::resolve_project_root(None));
            let mut roots = Vec::new();
            if let Some(d) = dir_override {
                roots.push(d);
            } else {
                roots.push(project.join("plugins"));
                roots.push(project.join(".tofu/plugins"));
            }
            let manifests = discover_plugin_manifests(&roots);
            let mut rows = Vec::new();
            for path in manifests {
                match verify_manifest_path(&path) {
                    Ok((_, m)) => rows.push(json!({
                        "id": m.plugin.id,
                        "name": m.plugin.name,
                        "version": m.plugin.version,
                        "capabilities": m.effective_capabilities(),
                        "valid": true,
                        "path": path.display().to_string(),
                    })),
                    Err(errors) => rows.push(json!({
                        "valid": false,
                        "errors": errors,
                        "path": path.display().to_string(),
                    })),
                }
            }
            if json_mode {
                println!("{}", python_pretty(&json!({ "plugins": rows })));
            } else if rows.is_empty() {
                println!("No plugins found.");
            } else {
                for r in &rows {
                    if r["valid"].as_bool() == Some(true) {
                        let caps = r["capabilities"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(",")
                            })
                            .unwrap_or_default();
                        println!(
                            "{}\t{}\t[{}]\t{}",
                            r["id"].as_str().unwrap_or("-"),
                            r["version"].as_str().unwrap_or("-"),
                            caps,
                            r["path"].as_str().unwrap_or("-")
                        );
                    } else {
                        println!("INVALID\t{}", r["path"].as_str().unwrap_or("-"));
                    }
                }
            }
            0
        }
        "verify" => {
            let target = positional
                .first()
                .map(PathBuf::from)
                .or(dir_override)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            match verify_manifest_path(&target) {
                Ok((path, m)) => {
                    if json_mode {
                        println!(
                            "{}",
                            python_pretty(&json!({
                                "ok": true,
                                "id": m.plugin.id,
                                "version": m.plugin.version,
                                "capabilities": m.effective_capabilities(),
                                "path": path.display().to_string(),
                            }))
                        );
                    } else {
                        println!(
                            "OK: {} v{} ({}) [{}]",
                            m.plugin.id,
                            m.plugin.version,
                            path.display(),
                            m.effective_capabilities().join(", ")
                        );
                    }
                    0
                }
                Err(errors) => {
                    if json_mode {
                        println!(
                            "{}",
                            python_pretty(&json!({
                                "ok": false,
                                "errors": errors,
                            }))
                        );
                    } else {
                        for err in &errors {
                            eprintln!("error: {err}");
                        }
                    }
                    1
                }
            }
        }
        other => {
            eprintln!("error: unknown plugin subcommand `{other}`");
            print_usage();
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_verify_and_list_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join("demo-plugin");
        let args: Vec<String> = vec![
            "init".into(),
            "acme.demo".into(),
            "--dir".into(),
            plugin_dir.display().to_string(),
            "--with-mcp".into(),
            "--with-skills".into(),
            "--with-storage".into(),
            "--with-ui".into(),
        ];
        assert_eq!(run(&args), 0);
        let (_, manifest) = verify_manifest_path(&plugin_dir).unwrap();
        assert_eq!(manifest.plugin.id, "acme.demo");
        assert_eq!(
            manifest.effective_capabilities(),
            vec!["mcp", "skills", "storage", "ui"]
        );
        let discovered = discover_plugin_manifests(&[tmp.path().to_path_buf()]);
        assert_eq!(discovered.len(), 1);
    }
}
