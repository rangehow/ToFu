//! `tofu project-memory` CLI and local stdio MCP server for cross-agent interoperability.
//!
//! Subcommands:
//! - `tofu project-memory status [--project PATH] [--json]`
//! - `tofu project-memory list [--project PATH] [--kind K] [--include-inactive] [--pending] [--trash] [--json]`
//! - `tofu project-memory check [--project PATH] [--json]`
//! - `tofu project-memory export [--project PATH] --out FILE [--label LABEL]`
//! - `tofu project-memory import <FILE> [--project PATH]`
//! - `tofu project-memory init-agents-link [--project PATH]`
//! - `tofu project-memory mcp [--project PATH]`  (stdio JSON-RPC 2.0 MCP server)

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tofu_memory::project_memory::portable::PortableProjectMemoryBundle;
use tofu_memory::project_memory::{
    render_rules_markdown, render_state_markdown, ActorClass, CreateMemoryRequest, MemoryKind,
    ProjectMemoryItem, ProjectMemoryStore, ReviewState, TrustClass, Visibility,
};

fn print_usage() {
    println!(
        "\
Usage: tofu project-memory <SUBCOMMAND> [OPTIONS]

Subcommands:
  status            Show .tofu/memory/ manifest, counts, rules, and sync watermarks
  list              List project memory cards (--kind, --include-inactive, --pending, --trash)
  check             Adopt legacy .tofu/memories/, check code-anchor staleness, rebuild INDEX.md
  export            Export a portable, secret-free, checksummed project memory bundle (--out FILE)
  import <FILE>     Import a portable bundle into this project (idempotent, tombstone-aware)
  init-agents-link  Add a 1-hop Project Memory pointer block to AGENTS.md
  mcp               Run a local stdio MCP server so external agents (Claude Code, Cursor, Codex, OpenCode) can query & propose memories"
    );
}

fn resolve_target_project(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    }
    if let Ok(env_path) = std::env::var("TOFU_PROJECT_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return fs::canonicalize(&p).unwrap_or(p);
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    fs::canonicalize(&cwd).unwrap_or(cwd)
}

pub fn run(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        print_usage();
        return 0;
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" | "help" => {
            print_usage();
            0
        }
        "status" => cmd_status(rest),
        "list" => cmd_list(rest),
        "check" => cmd_check(rest),
        "export" => cmd_export(rest),
        "import" => cmd_import(rest),
        "init-agents-link" => cmd_init_agents_link(rest),
        "mcp" => cmd_mcp(rest),
        other => {
            eprintln!("error: unknown project-memory subcommand `{other}`");
            print_usage();
            2
        }
    }
}

fn take_project_flag(args: &[String]) -> (Option<PathBuf>, bool, Vec<String>) {
    let mut project = None;
    let mut json_out = false;
    let mut extra = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                if let Some(val) = args.get(i + 1) {
                    project = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
            }
            s if s.starts_with("--project=") => {
                project = Some(PathBuf::from(&s["--project=".len()..]));
                i += 1;
                continue;
            }
            "--json" => {
                json_out = true;
                i += 1;
                continue;
            }
            other => {
                extra.push(other.to_owned());
                i += 1;
            }
        }
    }
    (project, json_out, extra)
}

fn cmd_status(args: &[String]) -> i32 {
    let (project_opt, json_out, _) = take_project_flag(args);
    let root = resolve_target_project(project_opt.as_deref());
    let store = ProjectMemoryStore::new(&root);
    match store.snapshot(true) {
        Ok(snap) => {
            let active = snap.items.iter().filter(|i| i.is_active()).count();
            let pending = snap
                .items
                .iter()
                .filter(|i| i.is_active() && i.review_state == ReviewState::Pending)
                .count();
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "projectPath": root.to_string_lossy(),
                        "initialized": store.exists(),
                        "manifest": snap.manifest,
                        "counts": {
                            "active": active,
                            "pendingReview": pending,
                            "inactive": snap.items.len().saturating_sub(active),
                            "rules": snap.rules.len(),
                            "trash": snap.trash_items.len(),
                            "stale": snap.stale_anchors_by_id.len(),
                        },
                        "hasState": !snap.state.is_empty(),
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("Project:      {}", root.display());
                println!("Initialized:  {}", store.exists());
                println!("Project UID:  {}", snap.manifest.project_uid);
                println!("Git Mode:     {}", snap.manifest.git_mode.as_str());
                println!(
                    "Memories:     {} active ({} pending review), {} inactive, {} in trash",
                    active,
                    pending,
                    snap.items.len().saturating_sub(active),
                    snap.trash_items.len()
                );
                println!("Rules:        {}", snap.rules.len());
                println!("Stale cards:  {}", snap.stale_anchors_by_id.len());
                println!("Has STATE.md: {}", !snap.state.is_empty());
            }
            0
        }
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

fn cmd_list(args: &[String]) -> i32 {
    let (project_opt, json_out, extra) = take_project_flag(args);
    let mut include_inactive = false;
    let mut pending_only = false;
    let mut show_trash = false;
    let mut kind_filter: Option<MemoryKind> = None;
    let mut i = 0;
    while i < extra.len() {
        match extra[i].as_str() {
            "--include-inactive" => {
                include_inactive = true;
                i += 1;
            }
            "--pending" => {
                pending_only = true;
                i += 1;
            }
            "--trash" => {
                show_trash = true;
                i += 1;
            }
            "--kind" => {
                if let Some(val) = extra.get(i + 1) {
                    kind_filter = MemoryKind::parse(val);
                    i += 2;
                    continue;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    let root = resolve_target_project(project_opt.as_deref());
    let store = ProjectMemoryStore::new(&root);
    let items_res = if show_trash {
        store.list_trash()
    } else {
        store.list_items(include_inactive)
    };
    match items_res {
        Ok(items) => {
            let filtered: Vec<ProjectMemoryItem> = items
                .into_iter()
                .filter(|item| {
                    if let Some(k) = kind_filter {
                        if item.kind != k {
                            return false;
                        }
                    }
                    !(pending_only && item.review_state != ReviewState::Pending)
                })
                .collect();
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&filtered).unwrap_or_default()
                );
            } else if filtered.is_empty() {
                println!("No matching project memories found.");
            } else {
                for item in filtered {
                    println!(
                        "[{}] ({}|{}|rev:{}) {} — {}",
                        item.id,
                        item.kind.as_str(),
                        item.trust.as_str(),
                        item.revision,
                        item.title,
                        item.summary
                    );
                }
            }
            0
        }
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

fn cmd_check(args: &[String]) -> i32 {
    let (project_opt, json_out, _) = take_project_flag(args);
    let root = resolve_target_project(project_opt.as_deref());
    let store = ProjectMemoryStore::new(&root);
    let adopted = match store.adopt_legacy_flat_memories() {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error adopting legacy memories: {err}");
            return 1;
        }
    };
    let manifest = match store.rebuild_index() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("error rebuilding index: {err}");
            return 1;
        }
    };
    let snap = match store.snapshot(true) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error reading snapshot: {err}");
            return 1;
        }
    };
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "projectUid": manifest.project_uid,
                "revision": manifest.revision,
                "adoptedLegacy": adopted,
                "staleAnchorsById": snap.stale_anchors_by_id,
            }))
            .unwrap_or_default()
        );
    } else {
        println!(
            "Checked {} (uid={}, rev={}): adopted {} legacy file(s), {} card(s) with stale code anchors.",
            root.display(),
            manifest.project_uid,
            manifest.revision,
            adopted.adopted_ids.len(),
            snap.stale_anchors_by_id.len()
        );
    }
    0
}

fn cmd_export(args: &[String]) -> i32 {
    let (project_opt, _, extra) = take_project_flag(args);
    let mut out_path: Option<PathBuf> = None;
    let mut label: Option<String> = None;
    let mut i = 0;
    while i < extra.len() {
        match extra[i].as_str() {
            "--out" | "-o" => {
                if let Some(val) = extra.get(i + 1) {
                    out_path = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
                i += 1;
            }
            "--label" => {
                if let Some(val) = extra.get(i + 1) {
                    label = Some(val.clone());
                    i += 2;
                    continue;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    let root = resolve_target_project(project_opt.as_deref());
    let store = ProjectMemoryStore::new(&root);
    let bundle = match store.export_bundle(label.as_deref()) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("error exporting project memory: {err}");
            return 1;
        }
    };
    let encoded = match serde_json::to_string_pretty(&bundle) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error encoding bundle: {err}");
            return 1;
        }
    };
    if let Some(dest) = out_path {
        if let Err(err) = fs::write(&dest, encoded) {
            eprintln!("error writing {}: {err}", dest.display());
            return 1;
        }
        println!(
            "Exported {} item(s), {} rule(s), {} tombstone(s) (sha256={}) to {}",
            bundle.items.len(),
            bundle.rules.len(),
            bundle.tombstones.len(),
            &bundle.bundle_sha256[..12],
            dest.display()
        );
    } else {
        println!("{encoded}");
    }
    0
}

fn read_import_bundle_raw(path: &Path) -> Result<String, String> {
    let bytes = crate::companion::read_bounded_file_nofollow(
        path,
        tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES,
    )?;
    String::from_utf8(bytes).map_err(|err| err.to_string())
}

fn cmd_import(args: &[String]) -> i32 {
    let (project_opt, json_out, extra) = take_project_flag(args);
    let Some(file_arg) = extra.first() else {
        eprintln!("error: import requires a bundle file path");
        return 2;
    };
    let raw = match read_import_bundle_raw(Path::new(file_arg)) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error reading {file_arg}: {err}");
            return 1;
        }
    };
    let bundle: PortableProjectMemoryBundle = match serde_json::from_str(&raw) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("error parsing bundle JSON: {err}");
            return 1;
        }
    };
    let root = resolve_target_project(project_opt.as_deref());
    let store = ProjectMemoryStore::new(&root);
    match store.import_bundle(&bundle, ActorClass::Owner) {
        Ok(report) => {
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!(
                    "Imported into {} (uid={}): +{} new, ~{} updated, {} skipped unchanged, {} skipped tombstoned, {} rules, state_imported={}",
                    root.display(),
                    report.project_uid,
                    report.items_imported,
                    report.items_updated,
                    report.items_skipped_unchanged,
                    report.items_skipped_tombstoned,
                    report.rules_imported,
                    report.state_imported
                );
            }
            0
        }
        Err(err) => {
            eprintln!("error importing bundle: {err}");
            1
        }
    }
}

fn cmd_init_agents_link(args: &[String]) -> i32 {
    let (project_opt, _, _) = take_project_flag(args);
    let root = resolve_target_project(project_opt.as_deref());
    let store = ProjectMemoryStore::new(&root);
    match store.init_agents_md_link() {
        Ok(true) => {
            println!(
                "Added Project Memory 1-hop pointer to {}/AGENTS.md",
                root.display()
            );
            0
        }
        Ok(false) => {
            println!("AGENTS.md already contains the Project Memory pointer.");
            0
        }
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

// ── Lightweight Stdio MCP Server (`tofu project-memory mcp`) ─────────────────

fn cmd_mcp(args: &[String]) -> i32 {
    let (project_opt, _, _) = take_project_flag(args);
    let root = resolve_target_project(project_opt.as_deref());
    crate::mcp_serve::serve_stdio_blocking(crate::mcp_serve::McpServeConfig {
        domains: std::collections::BTreeSet::from([crate::mcp_serve::ProfileDomain::Memory]),
        project: root,
        api_url: std::env::var("TOFU_API_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        api_token_env: None,
    })
}

/// Pure JSON-RPC 2.0 MCP handler (also unit-testable without stdio).
pub fn handle_mcp_request(store: &ProjectMemoryStore, req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    // Notifications carry no `id` and expect no reply.
    let id = id?;
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    let result: Result<Value, (i64, String)> = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "resources": { "listChanged": false },
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": "tofu-project-memory",
                "version": crate::BUILTIN_APP_VERSION
            }
        })),
        "ping" => Ok(json!({})),
        "resources/list" => {
            let mut resources = vec![
                json!({
                    "uri": "memory://state",
                    "name": "Project State & Handoff (STATE.md)",
                    "mimeType": "text/markdown"
                }),
                json!({
                    "uri": "memory://rules",
                    "name": "Standing Project Rules (RULES.md)",
                    "mimeType": "text/markdown"
                }),
                json!({
                    "uri": "memory://index",
                    "name": "Project Memory 1-Hop Index (INDEX.md)",
                    "mimeType": "text/markdown"
                }),
            ];
            if let Ok(items) = store.list_items(false) {
                for item in items {
                    resources.push(json!({
                        "uri": format!("memory://item/{}", item.id),
                        "name": format!("[{}] {}", item.kind.as_str(), item.title),
                        "description": item.summary,
                        "mimeType": "text/markdown"
                    }));
                }
            }
            Ok(json!({ "resources": resources }))
        }
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            match uri {
                "memory://state" => store
                    .read_state()
                    .map(|s| {
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "text/markdown",
                                "text": render_state_markdown(&s)
                            }]
                        })
                    })
                    .map_err(|e| (-32000, e.to_string())),
                "memory://rules" => store
                    .read_rules()
                    .map(|r| {
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "text/markdown",
                                "text": render_rules_markdown(&r)
                            }]
                        })
                    })
                    .map_err(|e| (-32000, e.to_string())),
                "memory://index" => Ok(json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/markdown",
                        "text": store.read_index_markdown().unwrap_or_default()
                    }]
                })),
                other if other.starts_with("memory://item/") => {
                    let item_id = &other["memory://item/".len()..];
                    match store.get_item(item_id) {
                        Ok(Some(item)) => Ok(json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "text/markdown",
                                "text": tofu_memory::project_memory::render_memory_card_markdown(&item)
                            }]
                        })),
                        Ok(None) => Err((-32002, format!("memory item {item_id:?} not found"))),
                        Err(e) => Err((-32000, e.to_string())),
                    }
                }
                _ => Err((-32602, format!("unknown resource uri {uri:?}"))),
            }
        }
        "tools/list" => Ok(json!({
            "tools": [
                {
                    "name": "memory_search",
                    "description": "Search active repo-native project memories in .tofu/memory/.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "kind": { "type": "string", "enum": ["decision", "lesson", "context", "digest"] },
                            "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                        }
                    }
                },
                {
                    "name": "memory_get",
                    "description": "Read a specific project memory card by id with code-anchor staleness.",
                    "inputSchema": {
                        "type": "object",
                        "properties": { "id": { "type": "string" } },
                        "required": ["id"]
                    }
                },
                {
                    "name": "memory_state",
                    "description": "Read live STATE.md handoff and RULES.md standing project constraints.",
                    "inputSchema": { "type": "object", "properties": {} }
                },
                {
                    "name": "memory_propose",
                    "description": "Propose a new pending project memory card (inferred trust, secret-scanned, respects tombstones).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "kind": { "type": "string", "enum": ["decision", "lesson", "context", "digest"] },
                            "title": { "type": "string" },
                            "body": { "type": "string" },
                            "tags": { "type": "array", "items": { "type": "string" } },
                            "related_paths": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["title", "body"]
                    }
                }
            ]
        })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            handle_mcp_tool(store, name, &args)
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    })
}

fn handle_mcp_tool(
    store: &ProjectMemoryStore,
    name: &str,
    args: &Value,
) -> Result<Value, (i64, String)> {
    match name {
        "memory_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let kind_filter = args
                .get("kind")
                .and_then(Value::as_str)
                .and_then(MemoryKind::parse);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, 50))
                .unwrap_or(10);
            let items = store
                .list_items(false)
                .map_err(|e| (-32000, e.to_string()))?;
            let terms: Vec<&str> = query.split_whitespace().collect();
            let mut scored: Vec<(usize, ProjectMemoryItem)> = items
                .into_iter()
                .filter(|item| kind_filter.is_none_or(|k| item.kind == k))
                .filter_map(|item| {
                    if terms.is_empty() {
                        return Some((1, item));
                    }
                    let hay = format!(
                        "{} {} {} {}",
                        item.title.to_ascii_lowercase(),
                        item.summary.to_ascii_lowercase(),
                        item.tags.join(" ").to_ascii_lowercase(),
                        item.body.to_ascii_lowercase()
                    );
                    let score: usize = terms
                        .iter()
                        .map(|t| if hay.contains(t) { 1 } else { 0 })
                        .sum();
                    (score > 0).then_some((score, item))
                })
                .collect();
            scored.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.updated_at.cmp(&a.1.updated_at))
            });
            let hits: Vec<Value> = scored
                .into_iter()
                .take(limit)
                .map(|(score, item)| {
                    json!({
                        "id": item.id,
                        "kind": item.kind,
                        "title": item.title,
                        "summary": item.summary,
                        "trust": item.trust,
                        "review_state": item.review_state,
                        "tags": item.tags,
                        "related_paths": item.related_paths,
                        "score": score,
                        "path": format!(".tofu/memory/{}", item.relative_file_path()),
                    })
                })
                .collect();
            Ok(json!({
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string_pretty(&hits).unwrap_or_default()
                }]
            }))
        }
        "memory_get" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            match store.get_item(id) {
                Ok(Some(item)) => {
                    let stale = store.check_item_staleness(&item);
                    Ok(json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&json!({
                                "item": item,
                                "stale_anchors": stale,
                            })).unwrap_or_default()
                        }]
                    }))
                }
                Ok(None) => Ok(json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": format!("Memory {id:?} not found.") }]
                })),
                Err(e) => Ok(json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": e.to_string() }]
                })),
            }
        }
        "memory_state" => {
            let state = store.read_state().map_err(|e| (-32000, e.to_string()))?;
            let rules = store.read_rules().map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({
                "content": [{
                    "type": "text",
                    "text": format!(
                        "{}\n\n{}",
                        render_state_markdown(&state),
                        render_rules_markdown(&rules)
                    )
                }]
            }))
        }
        "memory_propose" => {
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .and_then(MemoryKind::parse)
                .unwrap_or(MemoryKind::Lesson);
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let body = args
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let tags = args
                .get("tags")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let related_paths = args
                .get("related_paths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            match store.create_item(CreateMemoryRequest {
                id: None,
                kind,
                title,
                summary: None,
                body,
                tags,
                related_paths,
                evidence: Vec::new(),
                trust: Some(TrustClass::Inferred),
                review_state: Some(ReviewState::Pending),
                visibility: Some(Visibility::RepoShared),
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: Some("external-mcp-agent".to_owned()),
                actor: ActorClass::ExternalAgent,
            }) {
                Ok(item) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "id": item.id,
                            "review_state": item.review_state,
                            "path": format!(".tofu/memory/{}", item.relative_file_path()),
                        })).unwrap_or_default()
                    }]
                })),
                Err(e) => Ok(json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": e.to_string() }]
                })),
            }
        }
        other => Err((-32602, format!("unknown tool {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn mcp_server_lists_searches_reads_and_proposes_safely() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ws = std::env::temp_dir().join(format!("tofu-cli-mcp-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&ws).unwrap();
        let store = ProjectMemoryStore::new(&ws);

        let init = handle_mcp_request(
            &store,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "tofu-project-memory");

        let prop = handle_mcp_request(
            &store,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "memory_propose",
                    "arguments": {
                        "kind": "decision",
                        "title": "Use MCP for external agents",
                        "body": "External IDE agents can query and propose memories safely."
                    }
                }
            }),
        )
        .unwrap();
        assert!(prop["result"]["isError"].is_null());

        let search = handle_mcp_request(
            &store,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "memory_search",
                    "arguments": { "query": "external agents" }
                }
            }),
        )
        .unwrap();
        let text = search["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Use MCP for external agents"));

        let _ = fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn w30_import_rejects_symlink_fifo_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let ws1 = dir.path().join("ws1");
        let ws2 = dir.path().join("ws2");
        fs::create_dir_all(&ws1).unwrap();
        fs::create_dir_all(&ws2).unwrap();
        let store1 = ProjectMemoryStore::new(&ws1);
        let bundle = store1.export_bundle(None).unwrap();
        let bundle_path = dir.path().join("bundle.json");
        fs::write(&bundle_path, serde_json::to_vec(&bundle).unwrap()).unwrap();

        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&bundle_path, &link).unwrap();
        assert_eq!(
            cmd_import(&[
                link.to_string_lossy().into(),
                "--project".into(),
                ws2.to_string_lossy().into(),
            ]),
            1
        );

        let fifo = dir.path().join("bundle.fifo");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let fifo_clone = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_import_bundle_raw(&fifo_clone));
        });
        let fifo_res = match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("read_import_bundle_raw blocked on FIFO");
            }
        };
        handle.join().unwrap();
        assert!(fifo_res.is_err());

        let huge = dir.path().join("huge.json");
        fs::File::create(&huge)
            .unwrap()
            .set_len(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES as u64 + 1)
            .unwrap();
        assert!(read_import_bundle_raw(&huge)
            .unwrap_err()
            .contains("exceeds"));
        assert_eq!(
            cmd_import(&[
                huge.to_string_lossy().into(),
                "--project".into(),
                ws2.to_string_lossy().into(),
            ]),
            1
        );
        assert_eq!(
            cmd_import(&[
                bundle_path.to_string_lossy().into(),
                "--project".into(),
                ws2.to_string_lossy().into(),
            ]),
            0
        );
    }
}
