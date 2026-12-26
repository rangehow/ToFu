use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Map, Value};
use tofu_paper::build_runner::toolchain::{subprocess_output_max_bytes, BoundedOutput};

use crate::engine::tools::coordination_runtime::{
    append_owner_delegation_audit, binding_key, check_owner_standing_delegation,
    list_owned_assignments, normalize_project_path, now_iso, now_unix_ms, owner_registered_folders,
    project_dispatch_commit, project_dispatch_get, project_dispatch_load_collection_values,
    read_conversation_doc, record_get, record_list_all, record_put, resolve_conversation_model,
    router_home_path, sha256_hex, summarize_project_directory, top_level_workspace_entries,
    watchdog_home_path, CoordinationContext, COORDINATION_BINDING_NAMESPACE,
};
use crate::engine::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT;
use crate::engine::tools::paper_studio::run_bounded_subprocess;
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

use super::*;

fn build_router_project_git_init_command(project_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(project_dir)
        .arg("init");
    cmd
}

fn init_router_project_git_repo(project_dir: &Path) -> std::io::Result<BoundedOutput> {
    let mut cmd = build_router_project_git_init_command(project_dir);
    run_bounded_subprocess(
        &mut cmd,
        DEFAULT_DOMAIN_CLI_TIMEOUT,
        subprocess_output_max_bytes(),
        "router_projects_git_init",
    )
}

pub(super) fn read_project_dispatch_lifecycle(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    project_path: &str,
) -> Option<String> {
    let head = project_dispatch_get(client, owner, project_path, "head", "root").ok()?;
    head.pointer("/value/state/projectLifecycle/state")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(super) fn commit_project_dispatch_lifecycle(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    project_path: &str,
    action: &str,
    reason: &str,
    evidence_turn_id: Option<&str>,
    evidence_dag_revision: Option<u64>,
    cmd_id: &str,
) -> Result<Value, String> {
    use tofu_channels_router::router::decision_gate::DecisionLifecycleState;
    use tofu_project::project_lifecycle::{FollowUpAction, ProjectFollowUp, ProjectLifecycle};
    use tofu_project::topology_tracker::TaskNodeState;
    let follow_action = match action {
        "pause" => FollowUpAction::Pause,
        "resume" => FollowUpAction::Resume,
        "archive" => FollowUpAction::Archive,
        other => return Err(format!("unsupported lifecycle action {other}")),
    };
    let now_ms = now_unix_ms() as i64;
    for attempt in 0..4u32 {
        let head_row = project_dispatch_get(client, owner, project_path, "head", "root")?;
        let head_rev = head_row.get("version").and_then(Value::as_u64).unwrap_or(0);
        let mut head_state = head_row
            .pointer("/value/state")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let typed_head =
            tofu_contracts::project_dispatch::ProjectDispatchHeadState::from_map(&head_state);
        let current: ProjectLifecycle = typed_head
            .project_lifecycle
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        if current.state == ProjectFollowUp::Archived && follow_action != FollowUpAction::Archive {
            return Err("owner_required_to_unarchive: Restoring archived follow-up requires the owner (docs/PROJECT_DISPATCH_DAG.md)".to_owned());
        }
        if follow_action == FollowUpAction::Archive {
            let dag_rev = if typed_head.dag_revision() > 0 {
                typed_head.dag_revision()
            } else {
                head_state
                    .get("dagRevision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            };
            if let Some(ev_rev) = evidence_dag_revision {
                if ev_rev != dag_rev {
                    return Err(format!(
                        "archive_gate_refused: evidence_dag_revision ({ev_rev}) does not match current dagRevision ({dag_rev})"
                    ));
                }
            }
            let task_nodes = project_dispatch_load_collection_values(
                client,
                owner,
                project_path,
                "task_nodes",
                None,
            )?;
            let active_nodes: Vec<&Value> = task_nodes
                .iter()
                .filter(|node| {
                    let rev = node
                        .get("dagRevision")
                        .or_else(|| node.get("dag_revision"))
                        .and_then(Value::as_u64);
                    dag_rev == 0 || rev.is_none() || rev == Some(dag_rev)
                })
                .collect();
            if active_nodes.is_empty() {
                return Err("archive_gate_refused: Autonomous archival requires a current, fully verified DAG with all active nodes succeeded and no open assignments or decisions (docs/PROJECT_DISPATCH_DAG.md)".to_owned());
            }
            let all_succeeded = active_nodes.iter().all(|node| {
                serde_json::from_value::<TaskNodeState>(
                    node.get("state").cloned().unwrap_or(Value::Null),
                )
                .is_ok_and(|st| matches!(st, TaskNodeState::Succeeded { .. }))
            });
            if !all_succeeded {
                return Err("archive_gate_refused: Autonomous archival requires every active DAG node to have succeeded".to_owned());
            }
            let decisions = project_dispatch_load_collection_values(
                client,
                owner,
                project_path,
                "decisions",
                None,
            )?;
            let has_pending_decision = decisions.iter().any(|val| {
                val.get("state")
                    .and_then(|s| serde_json::from_value::<DecisionLifecycleState>(s.clone()).ok())
                    .is_some_and(|st| matches!(st, DecisionLifecycleState::PendingOwner { .. }))
            });
            if has_pending_decision {
                return Err(
                    "archive_gate_refused: Autonomous archival cannot proceed while owner decisions are pending"
                        .to_owned(),
                );
            }
            let open_assignments = list_owned_assignments(client, owner)?
                .into_iter()
                .filter(|(_, val, _)| {
                    let p = val["project_path"]
                        .as_str()
                        .or_else(|| val["projectPath"].as_str())
                        .map(normalize_project_path)
                        .unwrap_or_default();
                    let status = val["status"].as_str().unwrap_or("");
                    p == project_path
                        && matches!(
                            status,
                            "pending" | "running" | "launching" | "waiting_dependencies"
                        )
                })
                .count();
            if open_assignments > 0 {
                return Err(format!(
                    "archive_gate_refused: Autonomous archival cannot proceed with {open_assignments} open worker assignment(s)"
                ));
            }
        }
        let next_lifecycle = ProjectLifecycle {
            state: follow_action.target(),
            revision: current.revision.saturating_add(1),
            reason: reason.to_owned(),
            updated_at_ms: now_ms,
            evidence_turn_id: evidence_turn_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        };
        let lifecycle_json = serde_json::to_value(&next_lifecycle)
            .map_err(|e| format!("serialize lifecycle: {e}"))?;
        head_state.insert("projectLifecycle".into(), lifecycle_json.clone());
        let event_id = format!(
            "lc_{}",
            &sha256_hex(format!("{cmd_id}:{attempt}:{now_ms}").as_bytes())[..20]
        );
        let change = json!({
            "collection": "lifecycle_events",
            "id": event_id,
            "expected_version": 0,
            "value": {
                "action": action,
                "reason": reason,
                "projectLifecycle": lifecycle_json,
                "actor": "global_router_l0",
            }
        });
        match project_dispatch_commit(
            client,
            owner,
            project_path,
            Some(head_rev),
            Some(Value::Object(head_state)),
            vec![change],
            Some(&format!("{cmd_id}:{attempt}")),
        ) {
            Ok(_) => return Ok(lifecycle_json),
            Err(err) if err.contains("database_conflict") && attempt < 3 => continue,
            Err(err) => return Err(err),
        }
    }
    Err("project.dispatch.commit lifecycle CAS did not converge".to_owned())
}

// ── Global Router tools ──────────────────────────────────────────────────────

pub(in crate::engine::tools) fn tool_get_router_projects(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let include_archived = args
        .get("include_archived")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let owner = cc.storage.owner_user_id;
    let rows = match record_list_all(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading router projects: {err}"),
                is_error: true,
            }
        }
    };
    let workers = list_owned_assignments(cc.storage.client, owner).unwrap_or_default();

    let router_home = cc.data_root.map(|r| router_home_path(r, owner));
    let watchdog_home = cc.data_root.map(|r| watchdog_home_path(r, owner));
    let mut projects = Vec::new();
    for row in rows {
        let val = &row["value"];
        let proj = val["projectPath"].as_str().unwrap_or("");
        let conv_id = val["conversationId"].as_str().unwrap_or("");
        if proj.is_empty() || conv_id.is_empty() {
            continue;
        }
        if router_home.as_deref() == Some(proj) || watchdog_home.as_deref() == Some(proj) {
            continue;
        }
        let dispatch_lifecycle = read_project_dispatch_lifecycle(cc.storage.client, owner, proj);
        let lifecycle = dispatch_lifecycle.as_deref().unwrap_or_else(|| {
            val.get("lifecycleState")
                .and_then(Value::as_str)
                .unwrap_or("active")
        });
        if lifecycle == "archived" && !include_archived {
            continue;
        }
        let active_workers = workers
            .iter()
            .filter(|(_, w, _)| {
                normalize_project_path(w["project_path"].as_str().unwrap_or(""))
                    == normalize_project_path(proj)
                    && matches!(w["status"].as_str(), Some("running" | "pending"))
            })
            .count();
        let conv_meta = read_conversation_doc(cc.storage.client, owner, conv_id, false).ok();
        let title = conv_meta
            .as_ref()
            .and_then(|d| {
                d["title"]
                    .as_str()
                    .or_else(|| d["metadata"]["title"].as_str())
            })
            .unwrap_or("");
        let proj_path_obj = Path::new(proj);
        let dir_exists = proj_path_obj.is_dir();
        let summary = dir_exists
            .then(|| summarize_project_directory(proj_path_obj))
            .flatten();
        let mut entry = json!({
            "project_path": proj,
            "conversation_id": conv_id,
            "title": title,
            "status": lifecycle,
            "directory_exists": dir_exists,
            "active_workers": active_workers,
            "binding_revision": row.get("version"),
        });
        if let Some(summary_text) = summary {
            entry["summary"] = json!(summary_text);
        }
        projects.push(entry);
    }
    let bound_paths: HashSet<String> = projects
        .iter()
        .filter_map(|p| p["project_path"].as_str().map(normalize_project_path))
        .collect();
    let mut workspace_roots = Vec::new();
    let mut seen_workspace_roots = HashSet::new();
    if let Some(data_root) = cc.data_root {
        for folder in owner_registered_folders(data_root, owner) {
            for root_path in folder.paths {
                let norm = normalize_project_path(&root_path.to_string_lossy());
                if !seen_workspace_roots.insert(norm.clone()) {
                    continue;
                }
                let is_bound = bound_paths.contains(&norm);
                let mut item = json!({
                    "name": folder.name,
                    "path": norm,
                    "bound": is_bound,
                });
                if let Some(summary_text) = summarize_project_directory(&root_path) {
                    item["summary"] = json!(summary_text);
                }
                if !is_bound {
                    let entries = top_level_workspace_entries(&root_path);
                    if !entries.is_empty() {
                        item["entries"] = json!(entries);
                    }
                }
                workspace_roots.push(item);
            }
        }
    }
    ToolRun::Finished {
        output: json!({
            "count": projects.len(),
            "projects": projects,
            "workspace_roots": workspace_roots,
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_router_project(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role != SessionRole::GlobalRouterL0 {
        return ToolRun::RefusedBeforeEntry {
            reason: "router_project requires GlobalRouterL0".into(),
        };
    }
    let owner = cc.storage.owner_user_id;
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list");

    if action == "list" {
        return tool_get_router_projects(cc, args);
    }

    let Some(raw_path) = args
        .get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: format!("Error: router_project(action={action:?}) requires `project_path`"),
            is_error: true,
        };
    };
    let path_obj = Path::new(raw_path);
    if !path_obj.is_absolute() {
        return ToolRun::Finished {
            output: "Error: project_path must be an absolute directory path".into(),
            is_error: true,
        };
    }

    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let is_write_action = action != "get";
    if is_write_action {
        let required_scope = match action {
            "pause" | "resume" | "archive" => "project_lifecycle",
            "repair_project" => "project_repair",
            _ => "lead_authority",
        };
        if let Err(detail) = check_owner_standing_delegation(cc, required_scope) {
            append_owner_delegation_audit(
                cc,
                &format!("router_project.{action}"),
                raw_path,
                reason,
                "refused_delegation_revoked",
                json!({}),
            );
            return ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "owner_delegation_revoked",
                    "detail": detail,
                })
                .to_string(),
                is_error: true,
            };
        }
    }

    match action {
        "get" => {
            let norm = normalize_project_path(raw_path);
            let key = binding_key(owner, &norm);
            match record_get(cc.storage.client, owner, COORDINATION_BINDING_NAMESPACE, &key) {
                Ok(row) if row.get("value").is_some_and(Value::is_object) => {
                    let conv_id = row["value"]["conversationId"].as_str().unwrap_or("");
                    let conv = (!conv_id.is_empty())
                        .then(|| read_conversation_doc(cc.storage.client, owner, conv_id, false).ok())
                        .flatten();
                    let dispatch_lifecycle =
                        read_project_dispatch_lifecycle(cc.storage.client, owner, &norm);
                    let status = dispatch_lifecycle.as_deref().unwrap_or_else(|| {
                        row["value"]["lifecycleState"]
                            .as_str()
                            .unwrap_or("active")
                    });
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "project_path": norm,
                            "status": status,
                            "binding": row["value"],
                            "version": row.get("version"),
                            "directory_exists": Path::new(&norm).is_dir(),
                            "conversation_settings": conv.as_ref().and_then(|d| d.get("settings").or_else(|| d["metadata"].get("settings"))),
                        })
                        .to_string(),
                        is_error: false,
                    }
                }
                Ok(_) => ToolRun::Finished {
                    output: json!({"ok": false, "error": "project_not_registered", "project_path": norm}).to_string(),
                    is_error: true,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error inspecting project: {err}"),
                    is_error: true,
                },
            }
        }
        "create" | "register" => {
            if action == "create" {
                if let Err(err) = std::fs::create_dir_all(path_obj) {
                    return ToolRun::Finished {
                        output: format!("Error creating project directory {raw_path}: {err}"),
                        is_error: true,
                    };
                }
                if args
                    .get("init_git")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
                    && !path_obj.join(".git").exists()
                {
                    let _ = init_router_project_git_repo(path_obj);
                }
            } else if !path_obj.is_dir() {
                return ToolRun::Finished {
                    output: format!("Error: directory does not exist for register: {raw_path}"),
                    is_error: true,
                };
            }
            let norm = normalize_project_path(raw_path);
            let key = binding_key(owner, &norm);
            let mut existing_ver: Option<u64> = None;
            let mut existing_lifecycle = "active".to_owned();
            if let Ok(existing) = record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &key,
            ) {
                if existing.get("value").is_some_and(Value::is_object) {
                    let existing_conv = existing["value"]["conversationId"]
                        .as_str()
                        .map(str::trim)
                        .unwrap_or("");
                    existing_ver = existing.get("version").and_then(Value::as_u64);
                    if let Some(ls) = existing["value"]["lifecycleState"].as_str() {
                        existing_lifecycle = ls.to_owned();
                    }
                    // If the binding already has a valid, non-empty conversationId
                    // whose conversation doc exists, return it directly.
                    // Otherwise (empty `conversationId == ""` or missing doc), re-provision!
                    if !existing_conv.is_empty()
                        && read_conversation_doc(cc.storage.client, owner, existing_conv, false)
                            .is_ok_and(|d| !d.is_null())
                    {
                        return ToolRun::Finished {
                            output: json!({
                                "ok": true,
                                "already_registered": true,
                                "project_path": norm,
                                "conversation_id": existing_conv,
                                "binding_revision": existing.get("version"),
                            })
                            .to_string(),
                            is_error: false,
                        };
                    }
                }
            }
            let conv_id = format!(
                "coordinator-{}",
                &sha256_hex(format!("{owner}:{norm}").as_bytes())[..32]
            );
            let default_title = Path::new(&norm)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| format!("Project Router · {n}"))
                .unwrap_or_else(|| "Project Router".to_owned());
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or(default_title);
            let model = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    resolve_conversation_model(
                        cc.storage.client,
                        owner,
                        cc.storage.conversation_id,
                        None,
                        cc.data_root,
                    )
                });
            let mut settings = Map::new();
            settings.insert("projectPath".into(), json!(norm));
            settings.insert("sessionRole".into(), json!("project_coordinator_l1"));
            if let Some(m) = model {
                settings.insert("model".into(), json!(m));
            }
            for (arg_k, set_k) in [
                ("worker_model", "workerModel"),
                ("fast_worker_model", "fastWorkerModel"),
                ("reviewer_model", "reviewerModel"),
                ("worker_thinking_depth", "workerThinkingDepth"),
            ] {
                if let Some(v) = args
                    .get(arg_k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    settings.insert(set_k.into(), json!(v));
                }
            }
            let now_ms = now_unix_ms();
            let conv_already_exists =
                read_conversation_doc(cc.storage.client, owner, &conv_id, false)
                    .is_ok_and(|d| !d.is_null());
            if !conv_already_exists {
                let create_p = json!({
                    "conv_id": conv_id,
                    "user_id": owner,
                    "title": title,
                    "created_at": now_ms,
                    "updated_at": now_ms,
                    "settings": Value::Object(settings),
                });
                if let Err(err) = cc.storage.client.command(
                    "conversation.create",
                    create_p.as_object(),
                    Some(&cc.storage.cmd_id(&format!("router-proj-conv:{conv_id}"))),
                    None,
                ) {
                    return ToolRun::Finished {
                        output: format!(
                            "Error creating project coordinator conversation: {}",
                            err.diagnostic()
                        ),
                        is_error: true,
                    };
                }
            }
            let binding_val = json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": norm,
                "conversationId": conv_id,
                "lifecycleState": existing_lifecycle,
                "updatedAt": now_iso(),
            });
            match record_put(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &key,
                binding_val,
                existing_ver.or(Some(0)),
                &cc.storage.cmd_id(&format!("router-proj-bind:{conv_id}")),
            ) {
                Ok(receipt) => {
                    append_owner_delegation_audit(
                        cc,
                        &format!("router_project.{action}"),
                        &norm,
                        reason,
                        "ok",
                        json!({"conversationId": conv_id, "reprovisioned": existing_ver.is_some()}),
                    );
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "action": action,
                            "reprovisioned": existing_ver.is_some(),
                            "project_path": norm,
                            "conversation_id": conv_id,
                            "title": title,
                            "binding_revision": receipt.get("version"),
                        })
                        .to_string(),
                        is_error: false,
                    }
                }
                Err(err) => ToolRun::Finished {
                    output: format!("Error binding project coordinator: {err}"),
                    is_error: true,
                },
            }
        }
        "update_defaults" | "update_settings" | "configure_router" => {
            let norm = normalize_project_path(raw_path);
            let key = binding_key(owner, &norm);
            let row = match record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &key,
            ) {
                Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
                Ok(_) => {
                    return ToolRun::Finished {
                        output: json!({"error": "project_not_registered", "project_path": norm})
                            .to_string(),
                        is_error: true,
                    }
                }
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error reading project binding: {err}"),
                        is_error: true,
                    }
                }
            };
            let conv_id = row["value"]["conversationId"].as_str().unwrap_or("");
            if conv_id.is_empty() {
                return ToolRun::Finished {
                    output: "Error: project binding has empty conversationId; re-register or repair_project first".into(),
                    is_error: true,
                };
            }
            let mut updates = Map::new();
            for (arg_k, set_k) in [
                ("model", "model"),
                ("worker_model", "workerModel"),
                ("fast_worker_model", "fastWorkerModel"),
                ("reviewer_model", "reviewerModel"),
                ("worker_thinking_depth", "workerThinkingDepth"),
            ] {
                if let Some(v) = args
                    .get(arg_k)
                    .or_else(|| args.get(set_k))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    updates.insert(set_k.into(), json!(v));
                }
            }
            if let Some(extra) = args
                .get("updates")
                .or_else(|| args.get("settings"))
                .and_then(Value::as_object)
            {
                let mut rejected_keys = Vec::new();
                for (k, v) in extra {
                    if REVERSIBLE_PROJECT_SETTINGS_ALLOWLIST.contains(&k.as_str()) {
                        updates.insert(k.clone(), v.clone());
                    } else {
                        rejected_keys.push(k.clone());
                    }
                }
                if !rejected_keys.is_empty() {
                    append_owner_delegation_audit(
                        cc,
                        &format!("router_project.{action}"),
                        &norm,
                        reason,
                        "refused_disallowed_setting",
                        json!({"rejectedKeys": rejected_keys}),
                    );
                    return ToolRun::Finished {
                        output: json!({
                            "ok": false,
                            "error": "disallowed_setting_keys",
                            "rejected_keys": rejected_keys,
                            "detail": "Only explicit reversible project/router settings may be updated under standing delegation.",
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
            }
            if updates.is_empty() {
                return ToolRun::Finished {
                    output: "Error: no settings fields provided to update".into(),
                    is_error: true,
                };
            }
            let upd = json!({
                "conv_id": conv_id,
                "user_id": owner,
                "updates": Value::Object(updates.clone()),
            });
            match cc.storage.client.command(
                "conversation.settings.update",
                upd.as_object(),
                Some(&cc.storage.cmd_id(&format!("router-proj-cfg:{conv_id}"))),
                None,
            ) {
                Ok(_) => {
                    append_owner_delegation_audit(
                        cc,
                        &format!("router_project.{action}"),
                        &norm,
                        reason,
                        "ok",
                        json!({"conversationId": conv_id, "updated": updates}),
                    );
                    ToolRun::Finished {
                        output: json!({"ok": true, "project_path": norm, "conversation_id": conv_id, "updated": updates}).to_string(),
                        is_error: false,
                    }
                }
                Err(err) => ToolRun::Finished {
                    output: format!("Error updating project settings: {}", err.diagnostic()),
                    is_error: true,
                },
            }
        }
        "pause" | "resume" | "archive" => {
            let norm = normalize_project_path(raw_path);
            let key = binding_key(owner, &norm);
            let row = match record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &key,
            ) {
                Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
                Ok(_) => {
                    return ToolRun::Finished {
                        output: json!({"error": "project_not_registered", "project_path": norm})
                            .to_string(),
                        is_error: true,
                    }
                }
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error reading project binding: {err}"),
                        is_error: true,
                    }
                }
            };
            let binding_lc = row["value"]["lifecycleState"].as_str().unwrap_or("active");
            if action == "resume" && binding_lc == "archived" {
                append_owner_delegation_audit(
                    cc,
                    "router_project.resume",
                    &norm,
                    reason,
                    "refused_owner_required_to_unarchive",
                    json!({"bindingLifecycleState": binding_lc}),
                );
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "owner_required_to_unarchive",
                        "project_path": norm,
                        "detail": "Restoring an archived project requires the owner's explicit action (docs/PROJECT_DISPATCH_DAG.md).",
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            let next_state = match action {
                "pause" => "paused",
                "resume" => "active",
                _ => "archived",
            };
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let evidence_dag_revision = args
                .get("evidence_dag_revision")
                .or_else(|| args.get("evidenceDagRevision"))
                .and_then(Value::as_u64);

            // 1. Update canonical `project.dispatch` head `projectLifecycle` + `lifecycle_events`.
            let dispatch_lifecycle = match commit_project_dispatch_lifecycle(
                cc.storage.client,
                owner,
                &norm,
                action,
                reason,
                Some(cc.storage.turn_id),
                evidence_dag_revision,
                &cc.storage
                    .cmd_id(&format!("router-proj-dispatch-lc:{action}")),
            ) {
                Ok(lc) => lc,
                Err(err) => {
                    append_owner_delegation_audit(
                        cc,
                        &format!("router_project.{action}"),
                        &norm,
                        reason,
                        "refused_lifecycle_gate",
                        json!({"error": err}),
                    );
                    let code = if err.starts_with("owner_required_to_unarchive:") {
                        "owner_required_to_unarchive"
                    } else if err.starts_with("archive_gate_refused:") {
                        "archive_gate_refused"
                    } else {
                        "project_dispatch_lifecycle_error"
                    };
                    return ToolRun::Finished {
                        output: json!({
                            "ok": false,
                            "error": code,
                            "project_path": norm,
                            "detail": err,
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
            };

            // 2. Keep `project.coordination.binding.v1` in lockstep.
            let mut val = row["value"].clone();
            val["lifecycleState"] = json!(next_state);
            val["updatedAt"] = json!(now_iso());
            if !reason.is_empty() {
                val["lifecycleReason"] = json!(reason);
            }
            match record_put(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &key,
                val,
                row.get("version").and_then(Value::as_u64),
                &cc.storage
                    .cmd_id(&format!("router-proj-state:{next_state}")),
            ) {
                Ok(_) => {
                    append_owner_delegation_audit(
                        cc,
                        &format!("router_project.{action}"),
                        &norm,
                        reason,
                        "ok",
                        json!({"status": next_state}),
                    );
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "action": action,
                            "project_path": norm,
                            "status": next_state,
                            "project_lifecycle": dispatch_lifecycle,
                        })
                        .to_string(),
                        is_error: false,
                    }
                }
                Err(err) => ToolRun::Finished {
                    output: format!("Error updating project binding lifecycle: {err}"),
                    is_error: true,
                },
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: unsupported router_project action {other:?}"),
            is_error: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_project_git_init_sets_non_interactive_env_and_initializes_repo() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_router_project_git_init_command(dir.path());
        assert!(cmd.get_envs().any(|(k, v)| {
            k == "GIT_TERMINAL_PROMPT" && v.and_then(|s| s.to_str()) == Some("0")
        }));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "-C");
        assert_eq!(args[1], dir.path().as_os_str());
        assert_eq!(args[2], "init");

        let out = init_router_project_git_repo(dir.path()).unwrap();
        assert!(out.status.success());
        assert!(dir.path().join(".git").is_dir());
    }
}
