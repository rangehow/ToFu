//! MCP curated catalog loading, server config construction, stale config migration,
//! and vendored bundle launcher parsing.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::RpcResult;
use crate::mcp::types_and_transport::{is_stdio, normalize_transport, py_truthy};

const CATALOG_JSON: &str = include_str!("catalog_data.json");
const MCP_CATALOG_CONTRACT: &str = "tofu.mcp-catalog/v1";
const MCP_LAUNCHERS_CONTRACT: &str = "tofu.mcp-launchers/v1";

const CATEGORIES: &[&str] = &[
    "Development",
    "Data & DB",
    "Communication",
    "Search & Web",
    "Productivity",
    "DevOps",
    "Finance",
    "Design",
    "Science & Research",
    "Local Life & Travel (China)",
    "Other",
    "Custom",
];

pub fn op_builtin_catalog(payload: &Value) -> RpcResult<Value> {
    let github_batch_path = payload
        .get("github_batch_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut entries: Vec<Value> = serde_json::from_str(CATALOG_JSON).unwrap_or_default();
    if github_batch_path.is_empty() {
        // The external batch tool is not bundled or published; without an
        // owner-supplied path its launch argument is unresolvable, so do not
        // offer a catalog card that can only fail.
        entries.retain(|entry| {
            !entry
                .get("args")
                .and_then(Value::as_array)
                .is_some_and(|args| {
                    args.iter()
                        .any(|arg| arg.as_str() == Some("__GITHUB_BATCH_PATH__"))
                })
        });
    } else {
        for entry in &mut entries {
            if let Some(args) = entry.get_mut("args").and_then(Value::as_array_mut) {
                for arg in args.iter_mut() {
                    if arg.as_str() == Some("__GITHUB_BATCH_PATH__") {
                        *arg = Value::String(github_batch_path.to_owned());
                    }
                }
            }
        }
    }
    Ok(Value::Array(entries))
}

pub fn op_parse_bundle_catalog(payload: &Value) -> RpcResult<Value> {
    let documents = payload
        .get("documents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut seen: HashSet<String> = payload
        .get("core_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut entries: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for doc_row in documents {
        let Some(dobj) = doc_row.as_object() else {
            continue;
        };
        let path = dobj.get("path").and_then(Value::as_str).unwrap_or("");
        let doc = dobj.get("document").unwrap_or(&Value::Null);
        let Some(doc_map) = doc.as_object() else {
            warnings.push(format!(
                "skipping catalog file {path}: not a {MCP_CATALOG_CONTRACT} document"
            ));
            continue;
        };
        if doc_map.get("contract").and_then(Value::as_str) != Some(MCP_CATALOG_CONTRACT) {
            warnings.push(format!(
                "skipping catalog file {path}: not a {MCP_CATALOG_CONTRACT} document"
            ));
            continue;
        }
        let Some(raw_entries) = doc_map.get("entries").and_then(Value::as_array) else {
            warnings.push(format!("skipping catalog file {path}: missing entries"));
            continue;
        };
        for entry in raw_entries {
            let Some(eobj) = entry.as_object() else {
                warnings.push(format!("skipping catalog entry in {path}"));
                continue;
            };
            let id = eobj.get("id").and_then(Value::as_str);
            let name = eobj.get("name").and_then(Value::as_str);
            let cat = eobj.get("category").and_then(Value::as_str);
            if let (Some(id), Some(_), Some(cat)) = (id, name, cat) {
                if CATEGORIES.contains(&cat) && !seen.contains(id) {
                    seen.insert(id.to_owned());
                    entries.push(entry.clone());
                    continue;
                }
            }
            warnings.push(format!("skipping catalog entry in {path}"));
        }
    }
    Ok(json!({"entries": entries, "warnings": warnings}))
}

pub fn obtain_credential_spec(entry: &Value) -> Option<&Value> {
    let specs = entry.get("env_specs").and_then(Value::as_array)?;
    specs
        .iter()
        .find(|spec| py_truthy(spec.get("required")) && py_truthy(spec.get("obtain_url")))
}

pub fn op_obtain_credential_spec(payload: &Value) -> RpcResult<Value> {
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    Ok(obtain_credential_spec(entry)
        .cloned()
        .unwrap_or(Value::Null))
}

pub fn op_reviewed_read_only_tools(payload: &Value) -> RpcResult<Value> {
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    let server_config = payload.get("server_config").unwrap_or(&Value::Null);
    let Some(reviewed) = entry.get("read_only_tools").and_then(Value::as_array) else {
        return Ok(Value::Array(Vec::new()));
    };
    if reviewed.is_empty() || !server_config.is_object() {
        return Ok(Value::Array(Vec::new()));
    }
    let cfg_url = server_config
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let entry_endpoint = entry.get("endpoint").and_then(Value::as_str);
    if normalize_transport(server_config) != normalize_transport(entry)
        || Some(cfg_url) != entry_endpoint
    {
        return Ok(Value::Array(Vec::new()));
    }
    Ok(Value::Array(reviewed.clone()))
}

pub fn op_build_server_config(payload: &Value) -> RpcResult<Value> {
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    let Some(eobj) = entry.as_object() else {
        return Ok(Value::Null);
    };
    let env_values = payload.get("env_values").and_then(Value::as_object);
    let mut config = Map::new();
    let transport = normalize_transport(entry);
    config.insert("transport".to_owned(), Value::String(transport));
    config.insert("enabled".to_owned(), Value::Bool(true));
    let desc = eobj
        .get("description")
        .or_else(|| eobj.get("name"))
        .cloned()
        .unwrap_or(Value::String(String::new()));
    config.insert("description".to_owned(), desc);
    if let Some(timeout) = eobj.get("timeout").filter(|v| py_truthy(Some(v))) {
        config.insert("timeout".to_owned(), timeout.clone());
    }
    let cfg_val = Value::Object(config.clone());
    if !is_stdio(&cfg_val) {
        let endpoint = eobj
            .get("endpoint")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        config.insert("url".to_owned(), endpoint);
        if let Some(headers) = eobj.get("headers").and_then(Value::as_object) {
            if !headers.is_empty() {
                config.insert("headers".to_owned(), Value::Object(headers.clone()));
            }
        }
    } else {
        if let Some(cmd) = eobj.get("command") {
            config.insert("command".to_owned(), cmd.clone());
        }
        let args = eobj
            .get("args")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        config.insert("args".to_owned(), Value::Array(args));
    }

    let env_specs = eobj
        .get("env_specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut spec_keys: HashSet<String> = HashSet::new();
    let mut env = Map::new();
    let mut extra_args: Vec<Value> = Vec::new();
    let mut missing_required: Vec<String> = Vec::new();

    for spec in env_specs {
        let Some(key) = spec.get("key").and_then(Value::as_str) else {
            continue;
        };
        if !key.is_empty() {
            spec_keys.insert(key.to_owned());
        }
        let val = env_values
            .and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .unwrap_or("");
        if val.is_empty() && py_truthy(spec.get("required")) {
            missing_required.push(key.to_owned());
        }
        match key {
            "FILESYSTEM_ALLOWED_DIRS" => {
                if !val.is_empty() {
                    for d in val.split(',') {
                        let d = d.trim();
                        if !d.is_empty() {
                            extra_args.push(Value::String(d.to_owned()));
                        }
                    }
                }
            }
            "POSTGRES_CONNECTION_STRING" | "SQLITE_DB_PATH" | "REDIS_URL" | "MONGODB_URI" => {
                if !val.is_empty() {
                    extra_args.push(Value::String(val.to_owned()));
                }
            }
            "ZAPIER_MCP_URL" => {
                if !val.is_empty() {
                    config.insert("url".to_owned(), Value::String(val.to_owned()));
                }
            }
            "SUPABASE_ACCESS_TOKEN" => {
                if !val.is_empty() {
                    extra_args.push(Value::String("--access-token".to_owned()));
                    extra_args.push(Value::String(val.to_owned()));
                }
            }
            _ => {
                if !val.is_empty() {
                    env.insert(key.to_owned(), Value::String(val.to_owned()));
                }
            }
        }
    }

    if let Some(ev) = env_values {
        for (k, v) in ev {
            if !spec_keys.contains(k) {
                if let Some(s) = v.as_str() {
                    if !s.trim().is_empty() {
                        env.insert(k.clone(), Value::String(s.to_owned()));
                    }
                }
            }
        }
    }
    if !extra_args.is_empty() {
        let entry_args = config
            .entry("args".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = entry_args.as_array_mut() {
            arr.extend(extra_args);
        }
    }
    if !env.is_empty() {
        config.insert("env".to_owned(), Value::Object(env));
    }
    Ok(json!({
        "config": config,
        "missing_required": missing_required,
    }))
}

// ── Stale Command Migration (lib/mcp/config.py) ─────────────────────────────

struct MigrationRule {
    match_command: &'static str,
    match_args: Option<&'static [&'static str]>,
    new_command: &'static str,
    new_args: &'static [&'static str],
}

/// The native lease server proxies the pinned upstream `overleaf-mcp-plus`
/// package and adds the paper build/read/release tools the preview consumes.
const OVERLEAF_LAUNCH_ARGS: &[&str] = &[];

const OVERLEAF_RULES: &[MigrationRule] = &[
    // Native entries are already current and must stay unchanged.
    MigrationRule {
        match_command: "tofu-overleaf-mcp",
        match_args: None,
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "tofu-overleaf-mcp",
        match_args: Some(&[]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    // Upstream uvx shapes, including the interim 0.3.2 exact-pin exemption,
    // migrate to the native provider that owns the same upstream child.
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&[
            "--exclude-newer-package",
            "overleaf-mcp-plus=false",
            "--from",
            "overleaf-mcp-plus[compile]==0.3.2",
            "overleaf-mcp",
        ]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&[
            "--from",
            "overleaf-mcp-plus[compile]==0.3.2",
            "overleaf-mcp",
        ]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "overleaf-mcp",
        match_args: None,
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "overleaf-mcp",
        match_args: Some(&[]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&[
            "--from",
            "overleaf-mcp-plus[compile]>=0.1.3",
            "--with",
            "mcp<2",
            "overleaf-mcp",
        ]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&["--from", "overleaf-mcp-plus[compile]", "overleaf-mcp"]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&[
            "--from",
            "overleaf-mcp-plus[compile]>=0.1.3",
            "overleaf-mcp",
        ]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&[
            "--from",
            "overleaf-mcp-plus[compile]==0.3.0",
            "overleaf-mcp",
        ]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&[
            "--exclude-newer",
            "2026-08-02T00:00:00Z",
            "--from",
            "overleaf-mcp-plus[compile]==0.3.0",
            "overleaf-mcp",
        ]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&[
            "--exclude-newer",
            "2026-08-14T00:00:00Z",
            "--from",
            "overleaf-mcp-plus[compile]==0.3.1",
            "overleaf-mcp",
        ]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
    MigrationRule {
        match_command: "uvx",
        match_args: Some(&[
            "--from",
            "overleaf-mcp-plus[compile]==0.3.1",
            "overleaf-mcp",
        ]),
        new_command: "tofu-overleaf-mcp",
        new_args: OVERLEAF_LAUNCH_ARGS,
    },
];

pub fn op_migrate_stale_entries(payload: &Value) -> RpcResult<Value> {
    let Some(mut config) = payload.get("config").and_then(Value::as_object).cloned() else {
        return Ok(json!({"changed": false, "config": {}}));
    };
    let mut changed = false;
    let mut migrations: Vec<Value> = Vec::new();
    for (name, rules) in [("overleaf", OVERLEAF_RULES)] {
        let Some(entry) = config.get_mut(name).and_then(Value::as_object_mut) else {
            continue;
        };
        if py_truthy(entry.get("url"))
            || entry
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or("stdio")
                != "stdio"
        {
            continue;
        }
        let cur_cmd = entry.get("command").and_then(Value::as_str);
        let cur_args_opt = entry.get("args");
        for rule in rules {
            if cur_cmd != Some(rule.match_command) {
                continue;
            }
            let args_match = match rule.match_args {
                None => cur_args_opt.is_none() || cur_args_opt == Some(&Value::Null),
                Some(expected) => cur_args_opt.and_then(Value::as_array).is_some_and(|arr| {
                    arr.len() == expected.len()
                        && arr
                            .iter()
                            .zip(expected.iter())
                            .all(|(v, &e)| v.as_str() == Some(e))
                }),
            };
            if !args_match {
                continue;
            }
            let new_args_val: Vec<Value> = rule
                .new_args
                .iter()
                .map(|s| Value::String((*s).to_owned()))
                .collect();
            if cur_cmd == Some(rule.new_command)
                && cur_args_opt.and_then(Value::as_array) == Some(&new_args_val)
            {
                continue;
            }
            let old_cmd = entry.get("command").cloned().unwrap_or(Value::Null);
            let old_args = entry.get("args").cloned().unwrap_or(Value::Null);
            entry.insert(
                "command".to_owned(),
                Value::String(rule.new_command.to_owned()),
            );
            entry.insert("args".to_owned(), Value::Array(new_args_val.clone()));
            migrations.push(json!({
                "name": name,
                "old_cmd": old_cmd,
                "old_args": old_args,
                "new_cmd": rule.new_command,
                "new_args": new_args_val,
            }));
            changed = true;
            break;
        }
    }
    Ok(json!({"changed": changed, "config": config, "migrations": migrations}))
}

// ── Bundle Launchers (lib/mcp/vendored.py) ──────────────────────────────────

pub fn op_parse_bundle_launchers(payload: &Value) -> RpcResult<Value> {
    let documents = payload
        .get("documents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut rows = Map::new();
    let mut warnings: Vec<String> = Vec::new();
    for item in documents {
        let Some(iobj) = item.as_object() else {
            continue;
        };
        let path = iobj.get("path").and_then(Value::as_str).unwrap_or("");
        let doc = iobj.get("document").unwrap_or(&Value::Null);
        let Some(dmap) = doc.as_object() else {
            warnings.push(format!("skipping launcher file {path}: not an object"));
            continue;
        };
        if dmap.get("contract").and_then(Value::as_str) != Some(MCP_LAUNCHERS_CONTRACT) {
            warnings.push(format!(
                "skipping launcher file {path}: not a {MCP_LAUNCHERS_CONTRACT} document"
            ));
            continue;
        }
        let Some(launchers) = dmap.get("launchers").and_then(Value::as_object) else {
            warnings.push(format!("skipping launcher file {path}: missing launchers"));
            continue;
        };
        let mut bad: Option<String> = None;
        for (name, row) in launchers {
            let Some(robj) = row.as_object() else {
                bad = Some(format!("{name}: row must be object"));
                break;
            };
            let sources = robj.get("sources").and_then(Value::as_array);
            let sources_ok = sources.is_some_and(|a| {
                !a.is_empty() && a.iter().all(|s| s.as_str().is_some_and(|t| !t.is_empty()))
            });
            if !sources_ok {
                bad = Some(format!("{name}: sources must be non-empty strings"));
                break;
            }
            let extra_val = robj.get("extra_sources");
            let extra_ok = match extra_val {
                None => true,
                Some(Value::Array(a)) => {
                    a.iter().all(|s| s.as_str().is_some_and(|t| !t.is_empty()))
                }
                _ => false,
            };
            if !extra_ok {
                bad = Some(format!("{name}: extra_sources must be strings"));
                break;
            }
            let mut out_row = Map::new();
            out_row.insert("sources".to_owned(), Value::Array(sources.unwrap().clone()));
            if let Some(Value::Array(extra)) = extra_val {
                if !extra.is_empty() {
                    out_row.insert("extra_sources".to_owned(), Value::Array(extra.clone()));
                }
            }
            rows.insert(name.clone(), Value::Object(out_row));
        }
        if let Some(err) = bad {
            warnings.push(format!("skipping launcher file {path}: {err}"));
        }
    }
    Ok(json!({"rows": rows, "warnings": warnings}))
}
