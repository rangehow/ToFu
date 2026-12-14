//! Storage-backed Global Router, Channel, and Watchdog built-in tool handlers
//! executed directly in-process by `ProductionToolPort`.
//!
//! Uses the exact durable `record.*` namespaces owned by `tofu-front-host`
//! (`project.coordination.binding.v1`, `router.instruction.v1`,
//! `router.portfolio.opportunity.v1`, `channels.v1`, `watchdog.signals.v1`) so
//! UI views, HTTP routes, and LLM tool calls share one authoritative state.

#![forbid(unsafe_code)]

use std::path::Path;
use std::process::Command;

use serde_json::{json, Map, Value};

use super::coordination_runtime::{
    append_owner_delegation_audit, binding_key, check_owner_standing_delegation, enqueue_live_turn,
    enqueue_or_steer_live_turn, job_conversation_id, list_active_conversation_jobs,
    list_owned_assignments, normalize_project_path, now_iso, now_unix_ms, project_dispatch_commit,
    project_dispatch_get, project_dispatch_list, project_dispatch_projects, read_conversation_doc,
    record_delete, record_get, record_list, record_list_all, record_put,
    resolve_conversation_model, router_home_path, sha256_hex, short_id, watchdog_home_path,
    CoordinationContext, COORDINATION_BINDING_NAMESPACE, QUESTIONS_NAMESPACE,
};
use super::storage_tools::format_utc_iso8601;
use super::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

const INSTRUCTION_NAMESPACE: &str = "router.instruction.v1";
const PORTFOLIO_NAMESPACE: &str = "router.portfolio.opportunity.v1";
const CHANNELS_NAMESPACE: &str = "channels.v1";
const WATCHDOG_SIGNALS_NAMESPACE: &str = "watchdog.signals.v1";
const WATCHDOG_OPEN_SIGNALS_NAMESPACE: &str = "router.watchdog.open.v1";
const WATCHDOG_RECHECKS_NAMESPACE: &str = "watchdog.rechecks.v1";
const WATCHDOG_MESSAGES_NAMESPACE: &str = "watchdog.messages.v1";
const WATCHDOG_META_NAMESPACE: &str = "watchdog.meta.v1";

/// Explicit allowlist of reversible conversation/composer settings writable
/// under the owner's standing delegation (`docs/ROUTER.md` R11 & R12).
/// Internal authority/identity keys (`_globalRouter`, `externalRuntime`,
/// `_conversationExecutionIdentity`, `projectPath`, etc.) are never admitted.
const REVERSIBLE_OWNER_SETTINGS_ALLOWLIST: &[&str] = &[
    "model",
    "fallbackModel",
    "preferredProviderId",
    "workerModel",
    "fastWorkerModel",
    "reviewerModel",
    "workerThinkingDepth",
    "thinkingDepth",
    "reasoningEffort",
    "uiLang",
    "autoTranslate",
    "searchMode",
    "memoryEnabled",
    "browserEnabled",
    "fetchEnabled",
    "codeExecEnabled",
    "imageGenEnabled",
    "schedulerEnabled",
];

const REVERSIBLE_PROJECT_SETTINGS_ALLOWLIST: &[&str] = &[
    "name",
    "color",
    "projectPaths",
    "readOnlyPaths",
    "collapsed",
    "order",
    "model",
    "fallbackModel",
    "preferredProviderId",
    "workerModel",
    "fastWorkerModel",
    "reviewerModel",
    "workerThinkingDepth",
    "thinkingDepth",
    "reasoningEffort",
    "searchMode",
    "memoryEnabled",
    "browserEnabled",
    "fetchEnabled",
    "codeExecEnabled",
    "imageGenEnabled",
    "schedulerEnabled",
];

fn owner_prefixed_key(owner: u64, id: &str) -> String {
    let prefix = format!("{owner}:");
    if id.starts_with(&prefix) {
        id.to_owned()
    } else {
        format!("{prefix}{id}")
    }
}

fn read_project_dispatch_lifecycle(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    project_path: &str,
) -> Option<String> {
    let head = project_dispatch_get(client, owner, project_path, "head", "root").ok()?;
    head.pointer("/value/state/projectLifecycle/state")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn commit_project_dispatch_lifecycle(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    project_path: &str,
    action: &str,
    reason: &str,
    cmd_id: &str,
) -> Result<Value, String> {
    use tofu_project::project_lifecycle::{FollowUpAction, ProjectLifecycle};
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
        let current: ProjectLifecycle = head_state
            .get("projectLifecycle")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let next_lifecycle = ProjectLifecycle {
            state: follow_action.target(),
            revision: current.revision.saturating_add(1),
            reason: reason.to_owned(),
            updated_at_ms: now_ms,
            evidence_turn_id: None,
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

pub(super) fn tool_get_router_projects(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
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
        projects.push(json!({
            "project_path": proj,
            "conversation_id": conv_id,
            "title": title,
            "status": lifecycle,
            "directory_exists": Path::new(proj).is_dir(),
            "active_workers": active_workers,
            "binding_revision": row.get("version"),
        }));
    }
    ToolRun::Finished {
        output: json!({"count": projects.len(), "projects": projects}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_router_project(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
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
        if let Err(detail) = check_owner_standing_delegation(cc.data_root, owner) {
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
                    let _ = Command::new("git")
                        .arg("-C")
                        .arg(path_obj)
                        .arg("init")
                        .output();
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

            // 1. Update canonical `project.dispatch` head `projectLifecycle` + `lifecycle_events`.
            let dispatch_lifecycle = match commit_project_dispatch_lifecycle(
                cc.storage.client,
                owner,
                &norm,
                action,
                reason,
                &cc.storage
                    .cmd_id(&format!("router-proj-dispatch-lc:{action}")),
            ) {
                Ok(lc) => lc,
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error committing project.dispatch lifecycle: {err}"),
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

fn find_standing_instruction(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    id: &str,
) -> Result<Option<(String, Value, Option<u64>)>, String> {
    let prefixed = owner_prefixed_key(owner, id);
    let r = record_get(client, owner, INSTRUCTION_NAMESPACE, &prefixed)?;
    if r.get("value").is_some_and(Value::is_object) {
        return Ok(Some((
            prefixed,
            r["value"].clone(),
            r.get("version").and_then(Value::as_u64),
        )));
    }
    if prefixed != id {
        let legacy = record_get(client, owner, INSTRUCTION_NAMESPACE, id)?;
        if legacy.get("value").is_some_and(Value::is_object) {
            return Ok(Some((
                id.to_owned(),
                legacy["value"].clone(),
                legacy.get("version").and_then(Value::as_u64),
            )));
        }
    }
    Ok(None)
}

fn find_proactive_question(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    guidance_id: &str,
) -> Result<Option<Value>, String> {
    let canonical_key = format!("{owner}:{coordinator_id}:{guidance_id}");
    let direct = record_get(client, owner, QUESTIONS_NAMESPACE, &canonical_key)?;
    if direct.get("value").is_some_and(Value::is_object) {
        return Ok(Some(direct["value"].clone()));
    }
    // Check router's own questions or other owner-prefixed records.
    if let Ok(rows) = record_list_all(
        client,
        owner,
        QUESTIONS_NAMESPACE,
        Some(&format!("{owner}:")),
    ) {
        for row in rows {
            let v = &row["value"];
            if v["guidanceId"].as_str() == Some(guidance_id)
                || v["id"].as_str() == Some(guidance_id)
            {
                return Ok(Some(v.clone()));
            }
        }
    }
    // Legacy unprefixed fallback.
    let legacy = record_get(client, owner, QUESTIONS_NAMESPACE, guidance_id)?;
    if legacy.get("value").is_some_and(Value::is_object) {
        return Ok(Some(legacy["value"].clone()));
    }
    Ok(None)
}

pub(super) fn tool_route_to_project(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role != SessionRole::GlobalRouterL0 {
        return ToolRun::RefusedBeforeEntry {
            reason: "route_to_project requires GlobalRouterL0".into(),
        };
    }
    let owner = cc.storage.owner_user_id;
    let Some(raw_path) = args
        .get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: route_to_project requires `project_path`".into(),
            is_error: true,
        };
    };
    let norm = normalize_project_path(raw_path);

    // Reject reserved system paths (`router_home` / `.tofu-watchdog`).
    if let Some(root) = cc.data_root {
        if norm == router_home_path(root, owner) || norm == watchdog_home_path(root, owner) {
            return ToolRun::Finished {
                output: json!({
                    "error": "system_path_not_routable",
                    "project_path": norm,
                    "detail": "System paths (router home and .tofu-watchdog) cannot be targets of route_to_project.",
                })
                .to_string(),
                is_error: true,
            };
        }
    }

    let key = binding_key(owner, &norm);
    let row = match record_get(cc.storage.client, owner, COORDINATION_BINDING_NAMESPACE, &key) {
        Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({
                    "error": "project_not_registered",
                    "project_path": norm,
                    "hint": "Call router_project(action=\"register\" or \"create\", project_path=...) first."
                })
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
    let Some(coord_conv) = row["value"]["conversationId"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: target project binding has no Coordinator conversationId".into(),
            is_error: true,
        };
    };
    if coord_conv == cc.storage.conversation_id {
        return ToolRun::Finished {
            output: json!({
                "error": "self_route_forbidden",
                "detail": "Global Router cannot route a turn into itself.",
            })
            .to_string(),
            is_error: true,
        };
    }

    // Reject paused or archived projects (check both `project.dispatch` and binding).
    let dispatch_lc = read_project_dispatch_lifecycle(cc.storage.client, owner, &norm);
    let binding_lc = row["value"]["lifecycleState"].as_str().unwrap_or("active");
    let effective_lc = dispatch_lc.as_deref().unwrap_or(binding_lc);
    if matches!(effective_lc, "paused" | "archived") || matches!(binding_lc, "paused" | "archived")
    {
        return ToolRun::Finished {
            output: json!({
                "error": "project_not_active",
                "project_path": norm,
                "status": if matches!(effective_lc, "paused" | "archived") { effective_lc } else { binding_lc },
                "detail": "Cannot route work to a paused or archived project; resume it with owner authorization first.",
            })
            .to_string(),
            is_error: true,
        };
    }
    let binding_rev = row["version"].as_u64().unwrap_or(1);

    let owner_excerpt = args
        .get("owner_excerpt")
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let note = args
        .get("note")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let source_turn = args
        .get("source_turn_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let source_steer = args
        .get("source_steer_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let instruction_id = args
        .get("instruction_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let answers_q = args
        .get("answers_question_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut forwarded = Map::new();
    forwarded.insert("conversationId".into(), json!(cc.storage.conversation_id));
    let mut trigger = Map::new();
    let mut forwarded_images: Vec<Value> = Vec::new();
    let mut forwarded_attachments: Vec<Value> = Vec::new();
    let mut resolved_text: Option<String> = None;
    let mut forward_as_human = false;

    // 1. Resolve `instruction_id` from durable `router.instruction.v1` storage.
    // Per docs/ROUTER.md R4, standing instructions forward as nonhuman input
    // (`virtual_user`) and never widen into fresh human authority.
    if let Some(iid) = instruction_id {
        let instr = match find_standing_instruction(cc.storage.client, owner, iid) {
            Ok(Some((_, doc, _))) => doc,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({
                        "error": "instruction_not_found",
                        "instruction_id": iid,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading standing instruction {iid}: {err}"),
                    is_error: true,
                };
            }
        };
        let state = instr["state"]
            .as_str()
            .or_else(|| instr["status"].as_str())
            .unwrap_or("active");
        if state != "active" {
            return ToolRun::Finished {
                output: json!({
                    "error": "instruction_not_active",
                    "instruction_id": iid,
                    "state": state,
                    "detail": "Standing instruction is paused or cancelled and cannot authorize forwarding.",
                })
                .to_string(),
                is_error: true,
            };
        }
        if let Some(instr_proj) = instr
            .get("projectPath")
            .or_else(|| instr.get("project_path"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .filter(|s| !s.is_empty())
        {
            if instr_proj != norm {
                return ToolRun::Finished {
                    output: json!({
                        "error": "instruction_project_mismatch",
                        "instruction_id": iid,
                        "instruction_project": instr_proj,
                        "target_project": norm,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
        }
        let body = instr
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let act = instr["action"].as_str().unwrap_or("").trim();
                let trig = instr["trigger"].as_str().unwrap_or("").trim();
                if !act.is_empty() && !trig.is_empty() {
                    Some(format!("When {trig}: {act}"))
                } else if !act.is_empty() {
                    Some(act.to_owned())
                } else {
                    None
                }
            });
        let Some(instr_text) = body else {
            return ToolRun::Finished {
                output: json!({
                    "error": "instruction_empty_body",
                    "instruction_id": iid,
                })
                .to_string(),
                is_error: true,
            };
        };
        let instr_source_turn = instr
            .get("sourceTurnId")
            .or_else(|| instr.get("source_turn_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(source_turn.unwrap_or("standing_instruction"));
        forwarded.insert("turnId".into(), json!(instr_source_turn));
        forwarded.insert("instructionId".into(), json!(iid));
        if let Some(st) = source_turn {
            trigger.insert("source_turn_id".into(), json!(st));
        }
        if let Some(ev) = args.get("event_id").and_then(Value::as_str) {
            trigger.insert("event_id".into(), json!(ev));
        }
        resolved_text = Some(instr_text);
    } else {
        // 2. Verify `source_turn_id` or `source_steer_id` against durable owner
        // input (`docs/ROUTER.md` R2). A model cannot mint human authority from
        // free-text `owner_excerpt` alone without a verified human source.
        if source_turn.is_none() && source_steer.is_none() {
            return ToolRun::Finished {
                output: json!({
                    "error": "owner_source_required",
                    "detail": "route_to_project requires `source_turn_id`, `source_steer_id`, or an active `instruction_id` (verbatim text alone cannot mint human authority).",
                })
                .to_string(),
                is_error: true,
            };
        }
        if let Some(tid) = source_turn {
            forwarded.insert("turnId".into(), json!(tid));
            let turn_query = json!({
                "conversation_id": cc.storage.conversation_id,
                "user_id": owner,
                "turn_id": tid,
                "include_projection": true,
            });
            let turn_doc = match cc.storage.client.query(
                "turn.get",
                turn_query.as_object(),
                None,
                None,
            ) {
                Ok(doc) if doc.is_object() => doc,
                Ok(_) => {
                    return ToolRun::Finished {
                        output: json!({
                            "error": "source_turn_not_found",
                            "source_turn_id": tid,
                            "detail": "The named source_turn_id does not exist in this conversation.",
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error reading source_turn_id {tid}: {}", err.diagnostic()),
                        is_error: true,
                    };
                }
            };
            let actor = turn_doc.get("actor").and_then(Value::as_str).unwrap_or("");
            if actor != "human" {
                return ToolRun::Finished {
                    output: json!({
                        "error": "source_turn_not_human",
                        "source_turn_id": tid,
                        "actor": actor,
                        "detail": "Only the owner's own human turns may be forwarded as project authorization.",
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            let proj = turn_doc.get("projection").unwrap_or(&Value::Null);
            if proj
                .pointer("/origin/forwardedFrom")
                .is_some_and(|v| !v.is_null())
            {
                return ToolRun::Finished {
                    output: json!({
                        "error": "cannot_reforward",
                        "source_turn_id": tid,
                        "detail": "A forwarded turn cannot be forwarded again.",
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            let source_content = proj
                .get("originalContent")
                .or_else(|| proj.get("content"))
                .and_then(Value::as_str)
                .map(tofu_channels_router::router::relay_forwarding::strip_router_evidence)
                .unwrap_or_default();
            if let Some(imgs) = proj.get("images").and_then(Value::as_array) {
                forwarded_images.extend(imgs.iter().cloned());
            }
            if let Some(atts) = proj.get("attachments").and_then(Value::as_array) {
                forwarded_attachments.extend(atts.iter().cloned());
            }
            if let Some(excerpt) = owner_excerpt {
                if !source_content.is_empty() && !source_content.contains(excerpt) {
                    return ToolRun::Finished {
                        output: json!({
                            "error": "owner_excerpt_mismatch",
                            "source_turn_id": tid,
                            "detail": "owner_excerpt must be an exact verbatim substring of the owner's source turn.",
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
                forwarded.insert("excerpt".into(), json!(sha256_hex(excerpt.as_bytes())));
                resolved_text = Some(excerpt.to_owned());
                forward_as_human = true;
            } else if !source_content.trim().is_empty() {
                resolved_text = Some(source_content.trim().to_owned());
                forward_as_human = true;
            }
        }
        if let Some(sid) = source_steer {
            forwarded.insert("steerId".into(), json!(sid));
            forwarded
                .entry("turnId".to_owned())
                .or_insert_with(|| json!(source_turn.unwrap_or(sid)));
            // Verify the steer against durable `_userSteerInjects` on the router
            // conversation's turns so a non-human steer can never be forwarded as
            // human authority.
            let find_steer_in_turn = |t: &Value| -> Option<Value> {
                t.pointer("/projection/_userSteerInjects")
                    .and_then(Value::as_array)
                    .and_then(|steers| {
                        steers.iter().find(|s| {
                            s.get("commandId").and_then(Value::as_str) == Some(sid)
                                || s.get("blockId")
                                    .and_then(Value::as_str)
                                    .is_some_and(|b| b.ends_with(sid))
                        })
                    })
                    .cloned()
            };
            let steer_doc = source_turn
                .and_then(|tid| {
                    cc.storage
                        .client
                        .query(
                            "turn.get",
                            json!({
                                "conversation_id": cc.storage.conversation_id,
                                "user_id": owner,
                                "turn_id": tid,
                                "include_projection": true,
                            })
                            .as_object(),
                            None,
                            None,
                        )
                        .ok()
                        .and_then(|t| find_steer_in_turn(&t))
                })
                .or_else(|| {
                    cc.storage
                        .client
                        .query(
                            "turn.list",
                            json!({
                                "conversation_id": cc.storage.conversation_id,
                                "user_id": owner,
                                "include_projection": true,
                            })
                            .as_object(),
                            None,
                            None,
                        )
                        .ok()
                        .and_then(|res| {
                            let turns = res
                                .as_array()
                                .or_else(|| res.get("items").and_then(Value::as_array))
                                .or_else(|| res.get("turns").and_then(Value::as_array))?;
                            turns.iter().rev().find_map(find_steer_in_turn)
                        })
                });
            let Some(steer_rec) = steer_doc else {
                return ToolRun::Finished {
                    output: json!({
                        "error": "source_steer_not_found",
                        "source_steer_id": sid,
                        "detail": "The named source_steer_id was not found on the current Turn.",
                    })
                    .to_string(),
                    is_error: true,
                };
            };
            let steer_actor = steer_rec
                .pointer("/author/actor")
                .and_then(Value::as_str)
                .unwrap_or("");
            if steer_actor != "human" {
                return ToolRun::Finished {
                    output: json!({
                        "error": "source_steer_not_human",
                        "source_steer_id": sid,
                        "actor": steer_actor,
                        "detail": "Only a human mid-reply steer may be forwarded as project authorization.",
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            let steer_text = steer_rec
                .pointer("/author/text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if resolved_text.is_none() {
                if let Some(excerpt) = owner_excerpt {
                    if !steer_text.is_empty() && !steer_text.contains(excerpt) {
                        return ToolRun::Finished {
                            output: json!({
                                "error": "owner_excerpt_mismatch",
                                "source_steer_id": sid,
                                "detail": "owner_excerpt must be an exact verbatim substring of the owner's steer.",
                            })
                            .to_string(),
                            is_error: true,
                        };
                    }
                    forwarded.insert("excerpt".into(), json!(sha256_hex(excerpt.as_bytes())));
                    resolved_text = Some(excerpt.to_owned());
                    forward_as_human = true;
                } else if !steer_text.is_empty() {
                    resolved_text = Some(steer_text.to_owned());
                    forward_as_human = true;
                }
            }
        }
    }

    // Carry explicit attachments passed on tool args as well.
    if let Some(atts) = args.get("attachments").and_then(Value::as_array) {
        forwarded_attachments.extend(atts.iter().cloned());
    }
    if let Some(imgs) = args.get("images").and_then(Value::as_array) {
        forwarded_images.extend(imgs.iter().cloned());
    }

    let Some(body_text) = resolved_text.filter(|s| !s.trim().is_empty()) else {
        return ToolRun::Finished {
            output: "Error: route_to_project requires a non-empty verbatim `owner_excerpt`, a valid `source_turn_id`, or an active `instruction_id` (note alone cannot authorize work)".into(),
            is_error: true,
        };
    };

    // 3. Resolve `answers_question_id` from `router.proactive.questions.v1`.
    if let Some(qid) = answers_q {
        match find_proactive_question(cc.storage.client, owner, coord_conv, qid) {
            Ok(Some(q_rec)) => {
                let restated =
                    tofu_channels_router::router::relay_forwarding::question_restatement(&q_rec);
                forwarded.insert("questionId".into(), json!(qid));
                forwarded.insert(
                    "question".into(),
                    json!(if restated.is_empty() {
                        qid.to_owned()
                    } else {
                        restated
                    }),
                );
            }
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({
                        "error": "question_not_found",
                        "answers_question_id": qid,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading question {qid}: {err}"),
                    is_error: true,
                };
            }
        }
    }

    let forwarded_val = Value::Object(forwarded);
    let trigger_val = Value::Object(trigger);
    let msg_projection = tofu_channels_router::router::relay_forwarding::forwarded_message(
        &body_text,
        &forwarded_val,
        note,
        &trigger_val,
        cc.storage.conversation_id,
        (!forwarded_images.is_empty()).then_some(forwarded_images.as_slice()),
        (!forwarded_attachments.is_empty()).then_some(forwarded_attachments.as_slice()),
    );
    let full_text = msg_projection["content"]
        .as_str()
        .unwrap_or(&body_text)
        .to_owned();

    let model = resolve_conversation_model(
        cc.storage.client,
        owner,
        coord_conv,
        Some(cc.storage.conversation_id),
        cc.data_root,
    )
    .unwrap_or_else(|| "default".to_owned());

    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!("project_coordinator_l1"));
    cfg.insert("projectPath".into(), json!(norm));
    cfg.insert("workspace".into(), json!(norm));
    cfg.insert("coordinatorBindingRevision".into(), json!(binding_rev));
    if let Some(root) = cc.data_root {
        let home = router_home_path(root, owner);
        if let Ok(router_row) = record_get(
            cc.storage.client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &home),
        ) {
            if let Some(router_rev) = router_row.get("version").and_then(Value::as_u64) {
                cfg.insert(
                    tofu_contracts::router_report_notice::ATTEMPT_DESTINATION.into(),
                    json!({
                        "owner": owner,
                        "projectPath": home,
                        "coordinatorId": cc.storage.conversation_id,
                        "bindingRevision": router_rev,
                    }),
                );
            }
        }
    }

    let cmd = args
        .get("idempotency_key")
        .and_then(Value::as_str)
        .map(|k| format!("route-proj:{coord_conv}:{k}"))
        .unwrap_or_else(|| cc.storage.cmd_id(&format!("route-proj:{coord_conv}")));
    let forward_actor = if forward_as_human {
        "human"
    } else {
        "virtual_user"
    };
    let forward_queue_kind = if forward_as_human { "real" } else { "peer_msg" };
    match enqueue_or_steer_live_turn(
        cc.storage.client,
        owner,
        coord_conv,
        &full_text,
        forward_actor,
        cfg,
        None,
        Some(msg_projection),
        false,
        true,
        forward_queue_kind,
        &cmd,
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "project_path": norm,
                "coordinator_conversation_id": coord_conv,
                "delivery": res["delivery"],
                "forwarded_from": forwarded_val,
                "turn_id": res["turn"]["turnId"].as_str(),
                "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                "task_id": res["attempt"]["taskId"].as_str(),
                "queue_id": res["queue_id"],
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error routing turn to project {norm}: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_router_portfolio(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
    let owner_prefix = format!("{owner}:");
    match action {
        "list" => match record_list_all(
            cc.storage.client,
            owner,
            PORTFOLIO_NAMESPACE,
            Some(&owner_prefix),
        ) {
            Ok(rows) => {
                let items: Vec<Value> = rows
                    .into_iter()
                    .filter_map(|r| r.get("value").cloned())
                    .collect();
                ToolRun::Finished {
                    output: json!({"count": items.len(), "opportunities": items}).to_string(),
                    is_error: false,
                }
            }
            Err(err) => ToolRun::Finished {
                output: format!("Error reading portfolio: {err}"),
                is_error: true,
            },
        },
        "upsert" | "update_state" => {
            let opp_id = args
                .get("opportunity_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    short_id(
                        "opp",
                        &format!("{}:{}:{}", owner, cc.storage.call_id, now_unix_ms()),
                    )
                });
            let key = owner_prefixed_key(owner, &opp_id);
            let existing = record_get(cc.storage.client, owner, PORTFOLIO_NAMESPACE, &key).ok();
            let version = existing
                .as_ref()
                .and_then(|r| r.get("version"))
                .and_then(Value::as_u64);
            let mut doc = existing
                .as_ref()
                .and_then(|r| r.get("value"))
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| {
                    json!({
                        "id": opp_id,
                        "owner": owner,
                        "state": "proposed",
                        "createdAt": now_iso(),
                        "created_at": now_iso(),
                    })
                });
            doc["owner"] = json!(owner);
            for field in ["project_path", "title", "state", "summary"] {
                if let Some(v) = args.get(field).filter(|v| !v.is_null()) {
                    doc[field] = v.clone();
                }
            }
            if let Some(p) = doc["project_path"].as_str().map(str::to_owned) {
                doc["projectPath"] = json!(p);
            }
            doc["updatedAt"] = json!(now_iso());
            doc["updated_at"] = json!(now_iso());
            match record_put(
                cc.storage.client,
                owner,
                PORTFOLIO_NAMESPACE,
                &key,
                doc.clone(),
                version,
                &cc.storage.cmd_id(&format!("portfolio:{opp_id}")),
            ) {
                Ok(_) => ToolRun::Finished {
                    output: json!({"ok": true, "opportunity": doc}).to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error saving portfolio opportunity: {err}"),
                    is_error: true,
                },
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: unsupported router_portfolio action {other:?}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_router_instruction_create(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let trigger = args
        .get("trigger")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let action_text = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_text = args
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let text = match (raw_text, trigger, action_text) {
        (Some(t), _, _) => t.to_owned(),
        (None, Some(tr), Some(ac)) => format!("When {tr}: {ac}"),
        _ => {
            return ToolRun::Finished {
                output:
                    "Error: router_instruction_create requires `trigger` and `action` (or `text`)"
                        .into(),
                is_error: true,
            };
        }
    };
    let id = short_id(
        "instr",
        &format!("{}:{}:{}", owner, cc.storage.call_id, now_unix_ms()),
    );
    let key = owner_prefixed_key(owner, &id);
    let project_path = args
        .get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let source_turn_id = args
        .get("source_turn_id")
        .or_else(|| args.get("sourceTurnId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = now_iso();
    let rec = json!({
        "id": id,
        "owner": owner,
        "user_id": owner,
        "routerConversationId": cc.storage.conversation_id,
        "sourceTurnId": source_turn_id,
        "title": args.get("title").and_then(Value::as_str).or(trigger).unwrap_or(&text),
        "trigger": trigger.unwrap_or(""),
        "action": action_text.unwrap_or(&text),
        "text": text,
        "projectPath": project_path,
        "project_path": project_path,
        "source_turn_id": if source_turn_id.is_empty() { Value::Null } else { json!(source_turn_id) },
        "state": "active",
        "status": "active",
        "createdAt": now,
        "updatedAt": now,
        "created_at": now,
        "updated_at": now,
    });
    match record_put(
        cc.storage.client,
        owner,
        INSTRUCTION_NAMESPACE,
        &key,
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("instr-create:{id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "instruction_id": id, "instruction": rec}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error creating standing instruction: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_router_instruction_list(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let include_cancelled = args
        .get("include_cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prefix = format!("{owner}:");
    match record_list_all(
        cc.storage.client,
        owner,
        INSTRUCTION_NAMESPACE,
        Some(&prefix),
    ) {
        Ok(rows) => {
            let items: Vec<Value> = rows
                .into_iter()
                .filter_map(|r| r.get("value").cloned())
                .filter(|v| {
                    let st = v["state"]
                        .as_str()
                        .or_else(|| v["status"].as_str())
                        .unwrap_or("active");
                    include_cancelled || st != "cancelled"
                })
                .collect();
            ToolRun::Finished {
                output: json!({"count": items.len(), "instructions": items}).to_string(),
                is_error: false,
            }
        }
        Err(err) => ToolRun::Finished {
            output: format!("Error listing standing instructions: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_router_instruction_cancel(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(id) = args
        .get("instruction_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: router_instruction_cancel requires `instruction_id`".into(),
            is_error: true,
        };
    };
    let next_state = match args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("cancel")
    {
        "pause" => "paused",
        "resume" => "active",
        _ => "cancelled",
    };
    let (stored_key, mut doc, version) =
        match find_standing_instruction(cc.storage.client, owner, id) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({"error": "instruction_not_found", "instruction_id": id})
                        .to_string(),
                    is_error: true,
                }
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading instruction: {err}"),
                    is_error: true,
                }
            }
        };
    doc["owner"] = json!(owner);
    doc["state"] = json!(next_state);
    doc["status"] = json!(next_state);
    let now = now_iso();
    doc["updatedAt"] = json!(now);
    doc["updated_at"] = json!(now);
    if let Some(r) = args.get("reason").and_then(Value::as_str) {
        doc["reason"] = json!(r);
    }
    match record_put(
        cc.storage.client,
        owner,
        INSTRUCTION_NAMESPACE,
        &stored_key,
        doc.clone(),
        version,
        &cc.storage.cmd_id(&format!("instr-{next_state}:{id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "instruction": doc}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error updating instruction: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_owner_settings(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role != SessionRole::GlobalRouterL0 {
        return ToolRun::RefusedBeforeEntry {
            reason: "owner_settings requires GlobalRouterL0".into(),
        };
    }
    let owner = cc.storage.owner_user_id;
    let action = args.get("action").and_then(Value::as_str).unwrap_or("get");
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let target_conv = cc
        .data_root
        .and_then(|root| {
            let home = router_home_path(root, owner);
            record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(owner, &home),
            )
            .ok()
            .and_then(|r| r["value"]["conversationId"].as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| cc.storage.conversation_id.to_owned());

    if matches!(action, "update" | "set") {
        if let Err(detail) = check_owner_standing_delegation(cc.data_root, owner) {
            append_owner_delegation_audit(
                cc,
                "owner_settings.update",
                &target_conv,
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
                if REVERSIBLE_OWNER_SETTINGS_ALLOWLIST.contains(&k.as_str()) {
                    updates.insert(k.clone(), v.clone());
                } else {
                    rejected_keys.push(k.clone());
                }
            }
            if !rejected_keys.is_empty() {
                append_owner_delegation_audit(
                    cc,
                    "owner_settings.update",
                    &target_conv,
                    reason,
                    "refused_disallowed_setting",
                    json!({"rejectedKeys": rejected_keys}),
                );
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "disallowed_setting_keys",
                        "rejected_keys": rejected_keys,
                        "detail": "Only explicit reversible owner settings may be modified under standing delegation.",
                    })
                    .to_string(),
                    is_error: true,
                };
            }
        }
        if updates.is_empty() {
            return ToolRun::Finished {
                output:
                    "Error: owner_settings(action=\"update\") requires at least one setting field"
                        .into(),
                is_error: true,
            };
        }
        let upd = json!({
            "conv_id": target_conv,
            "user_id": owner,
            "updates": Value::Object(updates.clone()),
        });
        match cc.storage.client.command(
            "conversation.settings.update",
            upd.as_object(),
            Some(&cc.storage.cmd_id("owner-settings")),
            None,
        ) {
            Ok(_) => {
                append_owner_delegation_audit(
                    cc,
                    "owner_settings.update",
                    &target_conv,
                    reason,
                    "ok",
                    json!({"updated": updates}),
                );
                ToolRun::Finished {
                    output: json!({"ok": true, "updated": updates}).to_string(),
                    is_error: false,
                }
            }
            Err(err) => ToolRun::Finished {
                output: format!("Error updating owner settings: {}", err.diagnostic()),
                is_error: true,
            },
        }
    } else {
        match read_conversation_doc(cc.storage.client, owner, &target_conv, false) {
            Ok(doc) => {
                let settings = doc
                    .get("settings")
                    .or_else(|| doc["metadata"].get("settings"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                ToolRun::Finished {
                    output:
                        json!({"ok": true, "conversation_id": target_conv, "settings": settings})
                            .to_string(),
                    is_error: false,
                }
            }
            Err(err) => ToolRun::Finished {
                output: format!("Error reading owner settings: {err}"),
                is_error: true,
            },
        }
    }
}

// ── Channel tools (`channels.v1` canonical keys & C7/C11 policies) ───────────

fn channel_role_gate(role: SessionRole, is_send: bool) -> Result<bool, ToolRun> {
    match role {
        SessionRole::GlobalRouterL0 | SessionRole::Unspecified => Ok(false),
        SessionRole::ProjectCoordinatorL1 | SessionRole::AttendedCoordinator if is_send => {
            // Coordinators may only send directly to the owner's command chat.
            Ok(true)
        }
        SessionRole::ProjectCoordinatorL1 | SessionRole::AttendedCoordinator => {
            Err(ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "{:?} is not permitted to manage external channels; only GlobalRouterL0 may inspect or configure channels",
                    role
                ),
            })
        }
        SessionRole::TaskWorkerL2 | SessionRole::Watchdog => Err(ToolRun::RefusedBeforeEntry {
            reason: format!("{:?} is not permitted to access external channels", role),
        }),
    }
}

fn default_channel_thread_doc(
    key: &tofu_channels_router::channels::model::ThreadKey,
) -> Map<String, Value> {
    json!({
        "key": key.as_str_repr(),
        "kind": key.kind,
        "title": "",
        "mode": Value::Null,
        "replyPolicy": Value::Null,
        "subscribers": [],
        "watermark": Value::Null,
        "sinceMs": Value::Null,
        "lastEventAtMs": Value::Null,
        "outboxSeq": 0,
    })
    .as_object()
    .expect("default thread doc is object")
    .clone()
}

fn channel_thread_arg(args: &Value) -> Option<&str> {
    args.get("thread")
        .or_else(|| args.get("thread_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn trigger_channel_outbox_wake(cc: &CoordinationContext<'_>) {
    if let Some(wake) = cc.channel_outbox_wake {
        wake(cc.storage.owner_user_id);
    }
}

pub(super) fn tool_channel_threads(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let channel_filter = args
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;

    let account_prefix = match channel_filter {
        Some(ch) => format!("u{owner}/account/{ch}"),
        None => format!("u{owner}/account/"),
    };
    let thread_prefix = match channel_filter {
        Some(ch) => format!("u{owner}/thread/{ch}:"),
        None => format!("u{owner}/thread/"),
    };

    let account_rows = match record_list_all(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&account_prefix),
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel accounts: {err}"),
                is_error: true,
            }
        }
    };
    let thread_rows = match record_list(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&thread_prefix),
        limit,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel threads: {err}"),
                is_error: true,
            }
        }
    };

    let account_by_channel: std::collections::HashMap<String, Value> = account_rows
        .iter()
        .filter_map(|row| {
            let key = row["key"].as_str()?;
            let ch = key.strip_prefix(&format!("u{owner}/account/"))?;
            Some((ch.to_owned(), row["value"].clone()))
        })
        .collect();
    let accounts: Vec<Value> = account_rows
        .into_iter()
        .filter_map(|row| {
            let key = row["key"].as_str()?;
            let channel = key.strip_prefix(&format!("u{owner}/account/"))?;
            let val = row.get("value")?;
            Some(json!({
                "channel": channel,
                "key": key,
                "enabled": val.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                "commandChat": val.get("commandChat").cloned().unwrap_or(Value::Null),
                "identity": val.get("identity").cloned().unwrap_or(Value::Null),
                "status": val.get("status").cloned().unwrap_or(Value::Null),
                "value": val,
            }))
        })
        .collect();
    let threads: Vec<Value> = thread_rows
        .into_iter()
        .filter_map(|row| {
            let key = row["key"].as_str()?;
            let canonical = key.strip_prefix(&format!("u{owner}/thread/"))?;
            let val = row.get("value")?;
            let mode = tofu_channels_router::channels::model::ThreadKey::parse(canonical)
                .ok()
                .map(|tk| {
                    let acc = account_by_channel.get(&tk.channel);
                    tofu_channels_router::channels::policy::effective_mode(&tk, Some(val), acc)
                })
                .unwrap_or_else(|| {
                    val.get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("off")
                        .to_owned()
                });
            let reply_policy =
                tofu_channels_router::channels::policy::effective_reply_policy(Some(val));
            Some(json!({
                "thread": canonical,
                "key": key,
                "title": val.get("title").and_then(Value::as_str).unwrap_or(""),
                "kind": val.get("kind").and_then(Value::as_str).unwrap_or(""),
                "mode": mode,
                "replyPolicy": reply_policy,
                "subscribers": val.get("subscribers").cloned().unwrap_or_else(|| json!([])),
                "lastEventAtMs": val.get("lastEventAtMs").cloned().unwrap_or(Value::Null),
                "value": val,
            }))
        })
        .collect();

    ToolRun::Finished {
        output: json!({
            "accounts": accounts,
            "count": threads.len(),
            "threads": threads,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_channel_read(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let raw_thread = channel_thread_arg(args);
    let event_id = args
        .get("event_id")
        .or_else(|| args.get("eventId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 200) as usize;

    // Resolve thread prefix (canonical `u{owner}/event/{thread}/`).
    let thread_canonical = if let Some(t) = raw_thread {
        match tofu_channels_router::channels::model::ThreadKey::parse(t) {
            Ok(parsed) => Some(parsed.as_str_repr()),
            Err(err) => {
                return ToolRun::Finished {
                    output: json!({"error": err.code, "detail": err.message}).to_string(),
                    is_error: true,
                };
            }
        }
    } else if let Some(eid) = event_id {
        tofu_channels_router::channels::model::parse_event_id(eid)
            .ok()
            .map(|(tk, _)| tk.as_str_repr())
    } else {
        None
    };

    let prefix = match &thread_canonical {
        Some(t) => format!("u{owner}/event/{t}/"),
        None => format!("u{owner}/event/"),
    };
    let rows = match record_list(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&prefix),
        if event_id.is_some() { 200 } else { limit },
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel events: {err}"),
                is_error: true,
            }
        }
    };
    let mut events = Vec::new();
    for row in rows {
        let key = row["key"].as_str().unwrap_or("");
        let val = &row["value"];
        if !val.is_object() {
            continue;
        }
        if let Some(eid) = event_id {
            let matches_id = val["eventId"].as_str() == Some(eid)
                || val["id"].as_str() == Some(eid)
                || val["externalId"].as_str() == Some(eid)
                || key.ends_with(eid);
            if !matches_id {
                continue;
            }
        }
        events.push(val.clone());
        if events.len() >= limit {
            break;
        }
    }
    ToolRun::Finished {
        output: json!({
            "thread": thread_canonical,
            "count": events.len(),
            "events": events,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_channel_send(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let require_command_chat = match channel_role_gate(cc.role, true) {
        Ok(req) => req,
        Err(refused) => return refused,
    };
    let owner = cc.storage.owner_user_id;
    let Some(raw_thread) = channel_thread_arg(args) else {
        return ToolRun::Finished {
            output: "Error: channel_send requires `thread` (e.g. dx:gid:<digits> or github:<owner>/<repo>#<number>)".into(),
            is_error: true,
        };
    };
    let key = match tofu_channels_router::channels::model::ThreadKey::parse(raw_thread) {
        Ok(k) => k,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"error": err.code, "detail": err.message}).to_string(),
                is_error: true,
            };
        }
    };
    let canonical = key.as_str_repr();
    let Some(text) = args
        .get("text")
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: channel_send requires non-empty `text`".into(),
            is_error: true,
        };
    };
    let idempotency_key = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("call:{}", cc.storage.call_id));
    let reply_to = args
        .get("reply_to")
        .or_else(|| args.get("reply_to_event_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let needs_approval = args
        .get("needs_approval")
        .or_else(|| args.get("require_approval"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attachments: Vec<Value> = args
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let authority = args
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("owner");
    let review: Vec<String> = args
        .get("review")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    // Load canonical account `u{owner}/account/{channel}` and thread `u{owner}/thread/{canonical}`.
    let account_key = format!("u{owner}/account/{}", key.channel);
    let account_row = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &account_key) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel account: {err}"),
                is_error: true,
            };
        }
    };
    let account_val = account_row
        .get("value")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(Value::Null);

    // L1 coordinators may send ONLY to the owner's command chat.
    if require_command_chat
        && !tofu_channels_router::channels::policy::is_command_chat(&canonical, Some(&account_val))
    {
        return ToolRun::RefusedBeforeEntry {
            reason: format!(
                "{:?} may only send to the owner's command chat; thread {canonical} is not the command chat",
                cc.role
            ),
        };
    }

    let thread_storage_key = format!("u{owner}/thread/{canonical}");
    let thread_row = match record_get(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &thread_storage_key,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel thread: {err}"),
                is_error: true,
            };
        }
    };
    let thread_version = thread_row
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let thread_val_opt = thread_row.get("value").filter(|v| v.is_object()).cloned();

    // Enforce C7/C11 admission policies via the single shared `tofu-channels-router` authority.
    let prepared = match tofu_channels_router::channels::outbox::dispatch(
        "channels.outbox.prepare_enqueue",
        &json!({
            "thread": canonical,
            "text": text,
            "idempotency_key": idempotency_key,
            "account": account_val,
            "thread_record": thread_val_opt,
            "authority": authority,
            "review": review,
            "reply_to": reply_to,
            "needs_approval": needs_approval,
            "attachments": attachments,
            "require_command_chat": require_command_chat,
        }),
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code, "detail": err.message}).to_string(),
                is_error: true,
            };
        }
    };

    let command = prepared["command"].as_bool().unwrap_or(false);
    let state = prepared["state"].as_str().unwrap_or("draft");
    let decided_by = prepared["decided_by"].as_str().unwrap_or("");
    let reply_external = prepared
        .get("reply_external")
        .cloned()
        .unwrap_or(Value::Null);

    // Deterministic `ob<24 hex>` id so `approval_code(&item_id)` is canonical 6-char hex
    // and idempotency retries resolve the same canonical key `u{owner}/outbox/{item_id}`.
    let item_id = format!(
        "ob{}",
        &sha256_hex(format!("{owner}:{canonical}:{idempotency_key}").as_bytes())[..24]
    );
    let outbox_key = format!("u{owner}/outbox/{item_id}");

    // Idempotency replay / conflict check.
    if let Ok(existing_row) = record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &outbox_key)
    {
        if existing_row.get("value").is_some_and(Value::is_object) {
            let stored = &existing_row["value"];
            if let Err(err) = tofu_channels_router::channels::outbox::dispatch(
                "channels.outbox.check_idempotency",
                &json!({
                    "stored": stored,
                    "text": text,
                    "reply_to": reply_to,
                    "attachments": attachments,
                }),
            ) {
                return ToolRun::Finished {
                    output: json!({"ok": false, "error": err.code, "detail": err.message})
                        .to_string(),
                    is_error: true,
                };
            }
            let title = thread_val_opt
                .as_ref()
                .and_then(|t| t["title"].as_str())
                .unwrap_or("");
            let view = tofu_channels_router::channels::model::outbox_item_view(stored, title)
                .unwrap_or_else(|_| stored.clone());
            return ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "replayed": true,
                    "item_id": item_id,
                    "state": stored["state"],
                    "approval_code": if stored["state"] == "draft" {
                        json!(tofu_channels_router::channels::model::approval_code(&item_id))
                    } else {
                        Value::Null
                    },
                    "item": view,
                })
                .to_string(),
                is_error: false,
            };
        }
    }

    let now_ms = now_unix_ms();
    let mut thread_obj = thread_val_opt
        .as_ref()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| default_channel_thread_doc(&key));
    let queue_seq = if state == "queued" {
        let next_seq = thread_obj
            .get("outboxSeq")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(1);
        thread_obj.insert("outboxSeq".into(), json!(next_seq));
        next_seq
    } else {
        // Drafts reserve queueSeq=0 so atomic `channels_approval` can promote them
        // to `thread.outboxSeq + 1 > 0` and clean up `outbox-active/{thread}/0000...-{id}`.
        0
    };

    let origin = json!({
        "conversationId": cc.storage.conversation_id,
        "taskId": cc.storage.task_id,
        "role": cc.role.as_str(),
    });
    let built = match tofu_channels_router::channels::outbox::dispatch(
        "channels.outbox.build_enqueue_record",
        &json!({
            "item_id": item_id,
            "thread": canonical,
            "text": text,
            "idempotency_key": idempotency_key,
            "state": state,
            "decided_by": decided_by,
            "command": command,
            "origin": origin,
            "created_at_ms": now_ms,
            "queue_seq": queue_seq,
            "reply_to": reply_to,
            "reply_external": reply_external,
            "authority": authority,
            "attachments": attachments,
            "account": account_val,
        }),
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code, "detail": err.message}).to_string(),
                is_error: true,
            };
        }
    };
    let record = built["record"].clone();

    // Persist thread `outboxSeq` (when advancing or creating thread doc).
    if state == "queued" || thread_version == 0 {
        if let Err(err) = record_put(
            cc.storage.client,
            owner,
            CHANNELS_NAMESPACE,
            &thread_storage_key,
            Value::Object(thread_obj.clone()),
            Some(thread_version),
            &cc.storage.cmd_id(&format!("ch-send-thread:{item_id}")),
        ) {
            return ToolRun::Finished {
                output: format!("Error updating channel thread outboxSeq: {err}"),
                is_error: true,
            };
        }
    }

    // Persist canonical outbox record `u{owner}/outbox/{item_id}`.
    if let Err(err) = record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &outbox_key,
        record.clone(),
        Some(0),
        &cc.storage.cmd_id(&format!("ch-send-outbox:{item_id}")),
    ) {
        return ToolRun::Finished {
            output: format!("Error writing canonical channel outbox record: {err}"),
            is_error: true,
        };
    }

    // Persist canonical active index `u{owner}/outbox-active/{thread}/{seq:020}-{item_id}`.
    let active_index_key = format!("u{owner}/outbox-active/{canonical}/{queue_seq:020}-{item_id}");
    if let Err(err) = record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &active_index_key,
        json!({"itemId": item_id}),
        Some(0),
        &cc.storage.cmd_id(&format!("ch-send-active:{item_id}")),
    ) {
        return ToolRun::Finished {
            output: format!("Error writing channel outbox-active index: {err}"),
            is_error: true,
        };
    }

    // Persist canonical audit index `u{owner}/audit/{channel}/{created_ms:013}-{item_id}` outside command chat.
    if !command {
        let audit_key = format!("u{owner}/audit/{}/{now_ms:013}-{item_id}", key.channel);
        let _ = record_put(
            cc.storage.client,
            owner,
            CHANNELS_NAMESPACE,
            &audit_key,
            json!({"itemId": item_id}),
            Some(0),
            &cc.storage.cmd_id(&format!("ch-send-audit:{item_id}")),
        );
    }

    if state == "queued" {
        trigger_channel_outbox_wake(cc);
    }

    let title = thread_obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let view = tofu_channels_router::channels::model::outbox_item_view(&record, title)
        .unwrap_or_else(|_| record.clone());
    let approval_code = if state == "draft" {
        Some(tofu_channels_router::channels::model::approval_code(
            &item_id,
        ))
    } else {
        None
    };

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "item_id": item_id,
            "thread": canonical,
            "state": state,
            "approval_code": approval_code,
            "item": view,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_channel_configure_thread(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(raw_thread) = channel_thread_arg(args) else {
        return ToolRun::Finished {
            output: "Error: channel_configure_thread requires `thread`".into(),
            is_error: true,
        };
    };
    let key = match tofu_channels_router::channels::model::ThreadKey::parse(raw_thread) {
        Ok(k) => k,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"error": err.code, "detail": err.message}).to_string(),
                is_error: true,
            };
        }
    };
    let canonical = key.as_str_repr();
    let storage_key = format!("u{owner}/thread/{canonical}");

    if let Some(mode_val) = args.get("mode").and_then(Value::as_str) {
        if !matches!(mode_val, "off" | "watch" | "mention" | "auto") {
            return ToolRun::Finished {
                output: format!(
                    "Error: invalid mode {mode_val:?}; expected one of off, watch, mention, auto"
                ),
                is_error: true,
            };
        }
    }
    let reply_policy_arg = args.get("reply_policy").or_else(|| args.get("replyPolicy"));
    if let Some(rp_val) = reply_policy_arg.and_then(Value::as_str) {
        if !matches!(rp_val, "never" | "notify" | "draft" | "auto") {
            return ToolRun::Finished {
                output: format!(
                    "Error: invalid reply_policy {rp_val:?}; expected one of never, notify, draft, auto"
                ),
                is_error: true,
            };
        }
    }

    let existing = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &storage_key) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel thread: {err}"),
                is_error: true,
            };
        }
    };
    let version = existing.get("version").and_then(Value::as_u64);
    let mut doc = existing
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| default_channel_thread_doc(&key));
    doc.insert("key".into(), json!(canonical));
    doc.insert("kind".into(), json!(key.kind));

    if let Some(mode_v) = args.get("mode") {
        doc.insert("mode".into(), mode_v.clone());
    }
    if let Some(rp_v) = reply_policy_arg {
        doc.insert("replyPolicy".into(), rp_v.clone());
    }
    if let Some(auto_reply) = args.get("auto_reply").and_then(Value::as_bool) {
        if reply_policy_arg.is_none() {
            doc.insert(
                "replyPolicy".into(),
                json!(if auto_reply { "auto" } else { "draft" }),
            );
        }
    }
    if let Some(title) = args.get("title").and_then(Value::as_str) {
        doc.insert("title".into(), json!(title));
    }

    let account_opt = record_get(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &format!("u{owner}/account/{}", key.channel),
    )
    .ok()
    .and_then(|r| r.get("value").filter(|v| v.is_object()).cloned());
    let doc_val = Value::Object(doc);
    match record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &storage_key,
        doc_val.clone(),
        version,
        &cc.storage.cmd_id(&format!("ch-cfg:{canonical}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "thread": canonical,
                "mode": tofu_channels_router::channels::policy::effective_mode(
                    &key,
                    Some(&doc_val),
                    account_opt.as_ref(),
                ),
                "replyPolicy": tofu_channels_router::channels::policy::effective_reply_policy(Some(&doc_val)),
                "thread_record": doc_val,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error configuring channel thread: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_channel_subscription(
    cc: &CoordinationContext<'_>,
    args: &Value,
    subscribe: bool,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(raw_thread) = channel_thread_arg(args) else {
        return ToolRun::Finished {
            output: "Error: `thread` is required".into(),
            is_error: true,
        };
    };
    let key = match tofu_channels_router::channels::model::ThreadKey::parse(raw_thread) {
        Ok(k) => k,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"error": err.code, "detail": err.message}).to_string(),
                is_error: true,
            };
        }
    };
    let canonical = key.as_str_repr();
    let conversation_id = args
        .get("conversation_id")
        .or_else(|| args.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let proj = args.get("project_path").and_then(Value::as_str)?;
            record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(owner, proj),
            )
            .ok()
            .and_then(|r| r["value"]["conversationId"].as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| cc.storage.conversation_id.to_owned());

    let storage_key = format!("u{owner}/thread/{canonical}");
    let existing = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &storage_key) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel thread: {err}"),
                is_error: true,
            };
        }
    };
    let version = existing.get("version").and_then(Value::as_u64);
    let mut doc = existing
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| default_channel_thread_doc(&key));
    doc.insert("key".into(), json!(canonical));
    doc.insert("kind".into(), json!(key.kind));

    let mut subscribers: Vec<String> = doc
        .get("subscribers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if subscribe {
        if !subscribers.iter().any(|s| s == &conversation_id) {
            subscribers.push(conversation_id.clone());
        }
    } else {
        subscribers.retain(|s| s != &conversation_id);
    }
    doc.insert("subscribers".into(), json!(subscribers));

    match record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &storage_key,
        Value::Object(doc),
        version,
        &cc.storage
            .cmd_id(&format!("ch-sub:{subscribe}:{canonical}:{conversation_id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "thread": canonical,
                "conversation_id": conversation_id,
                "subscribed": subscribe,
                "subscribers": subscribers,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error updating channel thread subscribers: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_channel_outbox(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    if let Some(item_id) = args
        .get("item_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let outbox_key = format!("u{owner}/outbox/{item_id}");
        return match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &outbox_key) {
            Ok(row) if row.get("value").is_some_and(Value::is_object) => {
                let item = &row["value"];
                let thread = item["thread"].as_str().unwrap_or("");
                let title = record_get(
                    cc.storage.client,
                    owner,
                    CHANNELS_NAMESPACE,
                    &format!("u{owner}/thread/{thread}"),
                )
                .ok()
                .and_then(|t| t["value"]["title"].as_str().map(str::to_owned))
                .unwrap_or_default();
                let view = tofu_channels_router::channels::model::outbox_item_view(item, &title)
                    .unwrap_or_else(|_| item.clone());
                ToolRun::Finished {
                    output: json!({"count": 1, "items": [view]}).to_string(),
                    is_error: false,
                }
            }
            Ok(_) => ToolRun::Finished {
                output: json!({"error": "outbox_item_not_found", "item_id": item_id}).to_string(),
                is_error: true,
            },
            Err(err) => ToolRun::Finished {
                output: format!("Error reading outbox item: {err}"),
                is_error: true,
            },
        };
    }

    let thread_filter = match channel_thread_arg(args) {
        Some(raw) => match tofu_channels_router::channels::model::ThreadKey::parse(raw) {
            Ok(k) => Some(k.as_str_repr()),
            Err(err) => {
                return ToolRun::Finished {
                    output: json!({"error": err.code, "detail": err.message}).to_string(),
                    is_error: true,
                };
            }
        },
        None => None,
    };
    let state_filter = args
        .get("state")
        .or_else(|| args.get("status"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100) as usize;

    let active_prefix = match &thread_filter {
        Some(t) => format!("u{owner}/outbox-active/{t}/"),
        None => format!("u{owner}/outbox-active/"),
    };
    let active_rows = match record_list_all(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&active_prefix),
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error listing channel outbox-active: {err}"),
                is_error: true,
            };
        }
    };

    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for row in active_rows {
        let Some(item_id) = row["value"]["itemId"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !seen.insert(item_id.to_owned()) {
            continue;
        }
        if let Ok(item_row) = record_get(
            cc.storage.client,
            owner,
            CHANNELS_NAMESPACE,
            &format!("u{owner}/outbox/{item_id}"),
        ) {
            if let Some(item) = item_row.get("value").filter(|v| v.is_object()) {
                if state_filter.is_some_and(|st| item["state"].as_str() != Some(st)) {
                    continue;
                }
                let view = tofu_channels_router::channels::model::outbox_item_view(item, "")
                    .unwrap_or_else(|_| item.clone());
                items.push(view);
                if items.len() >= limit {
                    break;
                }
            }
        }
    }

    // If the caller specifically asked for terminal states (e.g. `sent`, `discarded`),
    // also scan `u{owner}/outbox/` directly.
    if items.len() < limit
        && state_filter.is_some_and(|st| matches!(st, "sent" | "discarded" | "failed"))
    {
        if let Ok(all_rows) = record_list_all(
            cc.storage.client,
            owner,
            CHANNELS_NAMESPACE,
            Some(&format!("u{owner}/outbox/")),
        ) {
            for row in all_rows {
                let Some(item) = row.get("value").filter(|v| v.is_object()) else {
                    continue;
                };
                let id = item["id"].as_str().unwrap_or("");
                if id.is_empty() || !seen.insert(id.to_owned()) {
                    continue;
                }
                if thread_filter
                    .as_deref()
                    .is_some_and(|tf| item["thread"].as_str() != Some(tf))
                {
                    continue;
                }
                if state_filter.is_some_and(|st| item["state"].as_str() != Some(st)) {
                    continue;
                }
                let view = tofu_channels_router::channels::model::outbox_item_view(item, "")
                    .unwrap_or_else(|_| item.clone());
                items.push(view);
                if items.len() >= limit {
                    break;
                }
            }
        }
    }

    ToolRun::Finished {
        output: json!({"count": items.len(), "items": items}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_channel_outbox_approve(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = channel_role_gate(cc.role, false) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(item_id) = args
        .get("item_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: channel_outbox_approve requires `item_id`".into(),
            is_error: true,
        };
    };
    let decision = args
        .get("decision")
        .or_else(|| args.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("approve")
        .trim();

    let outbox_key = format!("u{owner}/outbox/{item_id}");

    match decision {
        "approve" => {
            for attempt in 0..4u32 {
                let row =
                    match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &outbox_key) {
                        Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
                        Ok(_) => {
                            return ToolRun::Finished {
                                output:
                                    json!({"error": "outbox_item_not_found", "item_id": item_id})
                                        .to_string(),
                                is_error: true,
                            }
                        }
                        Err(err) => {
                            return ToolRun::Finished {
                                output: format!("Error reading outbox item: {err}"),
                                is_error: true,
                            }
                        }
                    };
                let item_version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
                let item = row["value"].clone();
                let current_state = item["state"].as_str().unwrap_or("");
                if matches!(current_state, "queued" | "sending" | "unknown" | "sent") {
                    if current_state == "queued" {
                        trigger_channel_outbox_wake(cc);
                    }
                    let view = tofu_channels_router::channels::model::outbox_item_view(&item, "")
                        .unwrap_or(item);
                    return ToolRun::Finished {
                        output: json!({"ok": true, "changed": false, "item": view}).to_string(),
                        is_error: false,
                    };
                }
                if current_state != "draft" {
                    return ToolRun::Finished {
                        output: json!({
                            "ok": false,
                            "error": "invalid_state",
                            "detail": format!("Only drafts can be approved (state {current_state})"),
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
                let thread_id = item["thread"].as_str().unwrap_or("");
                let key = match tofu_channels_router::channels::model::ThreadKey::parse(thread_id) {
                    Ok(k) => k,
                    Err(err) => {
                        return ToolRun::Finished {
                            output: json!({"ok": false, "error": err.code, "detail": err.message})
                                .to_string(),
                            is_error: true,
                        };
                    }
                };
                let thread_storage_key = format!("u{owner}/thread/{thread_id}");
                let thread_row = match record_get(
                    cc.storage.client,
                    owner,
                    CHANNELS_NAMESPACE,
                    &thread_storage_key,
                ) {
                    Ok(r) => r,
                    Err(err) => {
                        return ToolRun::Finished {
                            output: format!("Error reading thread for approval: {err}"),
                            is_error: true,
                        };
                    }
                };
                let thread_version = thread_row
                    .get("version")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let mut thread_obj = thread_row
                    .get("value")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_else(|| default_channel_thread_doc(&key));
                let previous_seq = item["queueSeq"].as_u64().unwrap_or(0);
                let next_seq = thread_obj
                    .get("outboxSeq")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .max(previous_seq)
                    .saturating_add(1);
                thread_obj.insert("key".into(), json!(thread_id));
                thread_obj.insert("outboxSeq".into(), json!(next_seq));

                let now_ms = now_unix_ms();
                let transitioned = match tofu_channels_router::channels::outbox::dispatch(
                    "channels.outbox.transition_approve",
                    &json!({
                        "record": item,
                        "now_ms": now_ms,
                        "queue_seq": next_seq,
                        "by": "global_router_tool",
                        "turn_id": "",
                    }),
                ) {
                    Ok(v) => v,
                    Err(err) => {
                        return ToolRun::Finished {
                            output: json!({"ok": false, "error": err.code, "detail": err.message})
                                .to_string(),
                            is_error: true,
                        };
                    }
                };
                let mut next_item = transitioned["record"].clone();
                next_item["updatedAtMs"] = json!(now_ms);

                // Atomic `channels_approval` commit (same transaction as `outbox_approval.rs`).
                let approval_payload = json!({
                    "namespace": CHANNELS_NAMESPACE,
                    "user_id": owner,
                    "channels_approval": {
                        "item_id": item_id,
                        "item_version": item_version,
                        "previous_queue_seq": previous_seq,
                        "item": next_item,
                        "thread_version": thread_version,
                        "thread": Value::Object(thread_obj),
                    },
                });
                let cmd_id = cc
                    .storage
                    .cmd_id(&format!("ch-outbox-approve:{item_id}:{attempt}"));
                match cc.storage.client.command(
                    "record.put",
                    approval_payload.as_object(),
                    Some(&cmd_id),
                    None,
                ) {
                    Ok(_) => {
                        trigger_channel_outbox_wake(cc);
                        let view =
                            tofu_channels_router::channels::model::outbox_item_view(&next_item, "")
                                .unwrap_or(next_item);
                        return ToolRun::Finished {
                            output: json!({"ok": true, "decision": "approve", "item": view})
                                .to_string(),
                            is_error: false,
                        };
                    }
                    Err(err) if err.code == "database_conflict" && attempt < 3 => continue,
                    Err(err) => {
                        return ToolRun::Finished {
                            output: format!(
                                "Error committing atomic channel outbox approval: {}",
                                err.diagnostic()
                            ),
                            is_error: true,
                        };
                    }
                }
            }
            ToolRun::Finished {
                output: "Error: channel outbox approval CAS conflict did not converge".into(),
                is_error: true,
            }
        }
        "discard" | "cancel" => {
            let row = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &outbox_key) {
                Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
                Ok(_) => {
                    return ToolRun::Finished {
                        output: json!({"error": "outbox_item_not_found", "item_id": item_id})
                            .to_string(),
                        is_error: true,
                    }
                }
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error reading outbox item: {err}"),
                        is_error: true,
                    }
                }
            };
            let item_version = row.get("version").and_then(Value::as_u64);
            let item = &row["value"];
            let now_ms = now_unix_ms();
            let transitioned = match tofu_channels_router::channels::outbox::dispatch(
                "channels.outbox.transition_discard",
                &json!({
                    "record": item,
                    "now_ms": now_ms,
                    "by": "global_router_tool",
                    "turn_id": "",
                }),
            ) {
                Ok(v) => v,
                Err(err) => {
                    return ToolRun::Finished {
                        output: json!({"ok": false, "error": err.code, "detail": err.message})
                            .to_string(),
                        is_error: true,
                    };
                }
            };
            if transitioned["changed"].as_bool() == Some(false) {
                let view = tofu_channels_router::channels::model::outbox_item_view(item, "")
                    .unwrap_or_else(|_| item.clone());
                return ToolRun::Finished {
                    output: json!({"ok": true, "changed": false, "item": view}).to_string(),
                    is_error: false,
                };
            }
            let mut next_item = transitioned["record"].clone();
            next_item["updatedAtMs"] = json!(now_ms);
            if let Err(err) = record_put(
                cc.storage.client,
                owner,
                CHANNELS_NAMESPACE,
                &outbox_key,
                next_item.clone(),
                item_version,
                &cc.storage.cmd_id(&format!("ch-outbox-discard:{item_id}")),
            ) {
                return ToolRun::Finished {
                    output: format!("Error discarding outbox item: {err}"),
                    is_error: true,
                };
            }
            if let Some(thread_id) = item["thread"].as_str().filter(|s| !s.is_empty()) {
                let seq = item["queueSeq"].as_u64().unwrap_or(0);
                let active_key = format!("u{owner}/outbox-active/{thread_id}/{seq:020}-{item_id}");
                let _ = record_delete(
                    cc.storage.client,
                    owner,
                    CHANNELS_NAMESPACE,
                    &active_key,
                    None,
                    &cc.storage
                        .cmd_id(&format!("ch-outbox-discard-idx:{item_id}")),
                );
            }
            let view = tofu_channels_router::channels::model::outbox_item_view(&next_item, "")
                .unwrap_or(next_item);
            ToolRun::Finished {
                output: json!({"ok": true, "decision": "discard", "item": view}).to_string(),
                is_error: false,
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: invalid decision {other:?}; expected `approve` or `discard`"),
            is_error: true,
        },
    }
}

// ── Watchdog tools ───────────────────────────────────────────────────────────

fn format_once_schedule_utc(unix_ms: u64) -> String {
    let iso = format_utc_iso8601((unix_ms / 1000) as i64);
    let date_hm = iso.get(..16).unwrap_or(&iso).replace('T', " ");
    format!("once:{date_hm}")
}

fn parse_iso_utc_to_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let s = trimmed
        .strip_suffix('Z')
        .or_else(|| trimmed.strip_suffix("+00:00"))
        .or_else(|| trimmed.strip_suffix("-00:00"))
        .unwrap_or(trimmed);
    let (date, time) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let mut d_parts = date.split('-');
    let year: i64 = d_parts.next()?.parse().ok()?;
    let month: i64 = d_parts.next()?.parse().ok()?;
    let day: i64 = d_parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (time_no_frac, millis): (&str, u64) = match time.split_once('.') {
        Some((t, frac)) => {
            let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
            let ms = match digits.len() {
                0 => 0,
                1 => digits.parse::<u64>().unwrap_or(0) * 100,
                2 => digits.parse::<u64>().unwrap_or(0) * 10,
                _ => digits[..3].parse::<u64>().unwrap_or(0),
            };
            (t, ms)
        }
        None => (time, 0),
    };
    let mut t_parts = time_no_frac.split(':');
    let hour: i64 = t_parts.next()?.parse().ok()?;
    let minute: i64 = t_parts.next()?.parse().ok()?;
    let second: i64 = t_parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second;
    u64::try_from(secs)
        .ok()
        .map(|v| v.saturating_mul(1000).saturating_add(millis))
}

fn parse_timestamp_value_to_ms(value: Option<&Value>) -> Option<u64> {
    let val = value?;
    if let Some(n) = val.as_u64() {
        return if n == 0 {
            None
        } else if n < 1_000_000_000_000 {
            Some(n.saturating_mul(1000))
        } else {
            Some(n)
        };
    }
    if let Some(f) = val.as_f64() {
        if f > 0.0 && f.is_finite() {
            return Some(if f < 1_000_000_000_000.0 {
                (f * 1000.0) as u64
            } else {
                f as u64
            });
        }
    }
    val.as_str().and_then(parse_iso_utc_to_ms)
}

fn signal_last_seen_ms(val: &Value) -> u64 {
    parse_timestamp_value_to_ms(val.get("last_seen_ms"))
        .or_else(|| parse_timestamp_value_to_ms(val.get("updatedAtMs")))
        .or_else(|| parse_timestamp_value_to_ms(val.get("createdAtMs")))
        .or_else(|| parse_timestamp_value_to_ms(val.get("last_seen_at")))
        .or_else(|| parse_timestamp_value_to_ms(val.get("updated_at")))
        .or_else(|| parse_timestamp_value_to_ms(val.get("created_at")))
        .unwrap_or(0)
}

fn signal_conversation_id(val: &Value) -> Option<&str> {
    val.get("conversation_id")
        .or_else(|| val.get("conversationId"))
        .or_else(|| val.get("targetConversationId"))
        .or_else(|| val.get("sourceConversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_conversation_turn_fault_signal(val: &Value) -> bool {
    let kind = val
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "turn_failure"
            | "embedded_turn_failure"
            | "attempt_failure"
            | "turn_failed"
            | "provider_failure"
    ) {
        return true;
    }
    // Never auto-close channel-wide outbox/account faults on an unrelated turn success.
    if kind.contains("outbox") || kind.contains("channel") || kind.contains("storage") {
        return false;
    }
    let code = val
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if code.contains("outbox") || code.contains("channel") || code.contains("storage") {
        return false;
    }
    kind.is_empty() || kind.contains("turn") || kind.contains("attempt")
}

fn compact_signal_projection(val: &Value) -> Value {
    let mut obj = Map::new();
    for key in [
        "id",
        "signalId",
        "kind",
        "conversation_id",
        "conversationId",
        "code",
        "status",
        "occurrences",
        "last_seen_at",
        "last_seen_ms",
        "summary",
        "detail",
        "namespace",
    ] {
        if let Some(v) = val.get(key).filter(|v| !v.is_null()) {
            obj.insert(key.to_owned(), v.clone());
        }
    }
    Value::Object(obj)
}

pub(super) fn tool_watchdog_snapshot(cc: &CoordinationContext<'_>) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let bindings = record_list_all(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .unwrap_or_default();
    let workers = list_owned_assignments(cc.storage.client, owner).unwrap_or_default();
    let live_signals = record_list_all(
        cc.storage.client,
        owner,
        WATCHDOG_SIGNALS_NAMESPACE,
        Some("sig:"),
    )
    .unwrap_or_default();
    let legacy_open_signals = record_list_all(
        cc.storage.client,
        owner,
        WATCHDOG_OPEN_SIGNALS_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .unwrap_or_default();
    let active_jobs = match list_active_conversation_jobs(cc.storage.client, owner, None) {
        Ok(jobs) => jobs,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error querying active conversation jobs: {err}"),
                is_error: true,
            };
        }
    };

    // Query real `project.dispatch` heads + active `task_nodes` (NOT dead `project.dispatch.v1`).
    let mut dag_heads = Vec::new();
    let mut dag_nodes = Vec::new();
    if let Ok(project_heads) = project_dispatch_projects(cc.storage.client, owner, 64) {
        for head_row in project_heads {
            let val = &head_row["value"];
            let proj = val["projectPath"].as_str().unwrap_or("").to_owned();
            if proj.is_empty() {
                continue;
            }
            dag_heads.push(json!({
                "project_path": proj,
                "version": head_row.get("version"),
                "state": val.get("state").cloned().unwrap_or(Value::Null),
            }));
            if let Ok(node_rows) =
                project_dispatch_list(cc.storage.client, owner, &proj, "task_nodes", None, 64)
            {
                for nr in node_rows {
                    let raw_key = nr["key"].as_str().unwrap_or("");
                    let Some(node_id) = raw_key.rsplit(':').next().filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    if let Ok(doc) =
                        project_dispatch_get(cc.storage.client, owner, &proj, "task_nodes", node_id)
                    {
                        if let Some(mut node_val) =
                            doc.get("value").filter(|v| v.is_object()).cloned()
                        {
                            if let Some(obj) = node_val.as_object_mut() {
                                obj.entry("project_path".to_owned())
                                    .or_insert_with(|| json!(proj));
                            }
                            dag_nodes.push(node_val);
                        }
                    }
                }
            }
        }
    }

    // Query real `channels.v1` account status + active/failed/unknown outbox items.
    let mut channel_accounts = Vec::new();
    if let Ok(acc_rows) = record_list_all(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&format!("u{owner}/account/")),
    ) {
        for row in acc_rows {
            let key = row["key"].as_str().unwrap_or("");
            let channel = key
                .strip_prefix(&format!("u{owner}/account/"))
                .unwrap_or(key);
            let val = &row["value"];
            channel_accounts.push(json!({
                "channel": channel,
                "enabled": val.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                "commandChat": val.get("commandChat").cloned().unwrap_or(Value::Null),
                "status": val.get("status").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    let mut outbox_active = Vec::new();
    let mut outbox_issues = Vec::new();
    if let Ok(active_rows) = record_list_all(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&format!("u{owner}/outbox-active/")),
    ) {
        for row in active_rows {
            let Some(item_id) = row["value"]["itemId"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if let Ok(item_row) = record_get(
                cc.storage.client,
                owner,
                CHANNELS_NAMESPACE,
                &format!("u{owner}/outbox/{item_id}"),
            ) {
                if let Some(item) = item_row.get("value").filter(|v| v.is_object()) {
                    let st = item["state"].as_str().unwrap_or("");
                    let summary = json!({
                        "id": item_id,
                        "thread": item["thread"],
                        "state": st,
                        "error": item["error"],
                        "updatedAtMs": item["updatedAtMs"],
                    });
                    if matches!(st, "failed" | "unknown") {
                        outbox_issues.push(summary.clone());
                    }
                    outbox_active.push(summary);
                }
            }
        }
    }

    let mut seen_signal_ids = std::collections::HashSet::new();
    let mut open_signals: Vec<Value> = Vec::new();
    for r in live_signals {
        let Some(val) = r.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        if val["status"].as_str() == Some("resolved") {
            continue;
        }
        let id = val
            .get("id")
            .or_else(|| val.get("signalId"))
            .and_then(Value::as_str)
            .or_else(|| r.get("key").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        if !id.is_empty() && seen_signal_ids.insert(id) {
            open_signals.push(val.clone());
        }
    }
    for r in legacy_open_signals {
        let Some(val) = r.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        let owner_ok = val
            .get("owner")
            .and_then(Value::as_u64)
            .is_none_or(|o| o == owner);
        if !owner_ok || val["status"].as_str() == Some("resolved") {
            continue;
        }
        let id = val
            .get("signalId")
            .or_else(|| val.get("id"))
            .and_then(Value::as_str)
            .or_else(|| r.get("key").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        if !id.is_empty() && seen_signal_ids.insert(id) {
            let mut enriched = val.clone();
            if let Some(obj) = enriched.as_object_mut() {
                obj.entry("storageKey".to_owned())
                    .or_insert_with(|| r["key"].clone());
                obj.entry("namespace".to_owned())
                    .or_insert_with(|| json!(WATCHDOG_OPEN_SIGNALS_NAMESPACE));
            }
            open_signals.push(enriched);
        }
    }
    open_signals.sort_by_key(|a| std::cmp::Reverse(signal_last_seen_ms(a)));
    let newest_signal_ms = open_signals.first().map(signal_last_seen_ms).unwrap_or(0);
    let newest_signal_at = open_signals
        .first()
        .and_then(|s| {
            s.get("last_seen_at")
                .or_else(|| s.get("updated_at"))
                .or_else(|| s.get("created_at"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned);
    let mut by_kind_code: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut by_conv: std::collections::BTreeMap<
        String,
        (usize, std::collections::BTreeSet<String>),
    > = std::collections::BTreeMap::new();
    for sig in &open_signals {
        let kind = sig.get("kind").and_then(Value::as_str).unwrap_or("signal");
        let code = sig.get("code").and_then(Value::as_str).unwrap_or("unknown");
        *by_kind_code.entry(format!("{kind}:{code}")).or_insert(0) += 1;
        if let Some(conv) = signal_conversation_id(sig) {
            let entry = by_conv
                .entry(conv.to_owned())
                .or_insert_with(|| (0, std::collections::BTreeSet::new()));
            entry.0 += 1;
            entry.1.insert(code.to_owned());
        }
    }
    let by_conversation: Vec<Value> = by_conv
        .into_iter()
        .map(|(conv, (count, codes))| {
            json!({
                "conversation_id": conv,
                "count": count,
                "codes": codes.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();
    let open_signals_summary = json!({
        "total": open_signals.len(),
        "newest_last_seen_ms": newest_signal_ms,
        "newest_last_seen_at": newest_signal_at,
        "by_kind_code": by_kind_code,
        "by_conversation": by_conversation,
    });
    let compact_open_signals: Vec<Value> =
        open_signals.iter().map(compact_signal_projection).collect();
    let active_workers: Vec<Value> = workers
        .iter()
        .map(|(_, doc, _)| doc.clone())
        .filter(|w| matches!(w["status"].as_str(), Some("running" | "pending")))
        .collect();

    let board_ns = tofu_contracts::coordinator_board::namespace();
    let mut boards_summary = Vec::new();
    let leads: Vec<Value> = bindings
        .into_iter()
        .filter_map(|r| {
            let v = r.get("value")?;
            let conv_id = v["conversationId"].as_str()?;
            let proj = v["projectPath"].as_str()?;
            if conv_id.is_empty() || proj.is_empty() {
                return None;
            }
            let running = active_jobs
                .iter()
                .any(|j| job_conversation_id(j) == Some(conv_id));
            let lead_last_active_ms =
                read_conversation_doc(cc.storage.client, owner, conv_id, false)
                    .ok()
                    .and_then(|doc| {
                        parse_timestamp_value_to_ms(doc.pointer("/metadata/updated_at"))
                            .or_else(|| {
                                parse_timestamp_value_to_ms(doc.pointer("/metadata/updatedAt"))
                            })
                            .or_else(|| {
                                parse_timestamp_value_to_ms(doc.pointer("/metadata/updatedAtMs"))
                            })
                            .or_else(|| parse_timestamp_value_to_ms(doc.get("updated_at")))
                            .or_else(|| parse_timestamp_value_to_ms(doc.get("updatedAt")))
                            .or_else(|| parse_timestamp_value_to_ms(doc.get("updatedAtMs")))
                    })
                    .unwrap_or(0);
            let mut historical_unreviewed = 0usize;
            let mut actionable_unreviewed = 0usize;
            for (_, w, _) in &workers {
                if w["parent_conversation_id"].as_str() != Some(conv_id)
                    || !matches!(w["status"].as_str(), Some("completed" | "failed"))
                    || !w["review_status"].is_null()
                {
                    continue;
                }
                historical_unreviewed += 1;
                let completed_ms = parse_timestamp_value_to_ms(w.get("completed_at"))
                    .or_else(|| parse_timestamp_value_to_ms(w.get("updated_at")))
                    .unwrap_or(0);
                // A completed/failed worker is actionable only if it finished after
                // the lead's last activity (meaning the lead has not yet consumed
                // its settlement wake), or when lead activity is unknown.
                if lead_last_active_ms == 0 || completed_ms > lead_last_active_ms {
                    actionable_unreviewed += 1;
                }
            }
            let running_workers_for_lead = workers
                .iter()
                .filter(|(_, w, _)| {
                    w["parent_conversation_id"].as_str() == Some(conv_id)
                        && matches!(w["status"].as_str(), Some("running" | "pending"))
                })
                .count();

            // Read real `project.coordinator.progress.v1` board to detect stalled
            // `in_progress` / ready tasks when no worker is running.
            let board_key = tofu_contracts::coordinator_report::head_key(owner, proj, |s| {
                sha256_hex(s.as_bytes())
            });
            let mut board_in_progress = 0usize;
            let mut board_ready = 0usize;
            if let Ok(board_row) = record_get(cc.storage.client, owner, board_ns, &board_key) {
                let tasks_opt = board_row["value"]
                    .pointer("/board/tasks")
                    .or_else(|| board_row["value"].get("tasks"))
                    .and_then(Value::as_array);
                if let Some(tasks) = tasks_opt {
                    for t in tasks {
                        match t["status"].as_str().unwrap_or("") {
                            "in_progress" => board_in_progress += 1,
                            "pending" | "todo" | "ready" => board_ready += 1,
                            _ => {}
                        }
                    }
                    boards_summary.push(json!({
                        "project_path": proj,
                        "conversation_id": conv_id,
                        "total_tasks": tasks.len(),
                        "in_progress": board_in_progress,
                        "ready": board_ready,
                    }));
                }
            }
            let queued_items = cc
                .storage
                .client
                .query(
                    "queue.list",
                    json!({"user_id": owner, "conv_id": conv_id}).as_object(),
                    None,
                    None,
                )
                .ok()
                .and_then(|val| val.as_array().map(Vec::len))
                .unwrap_or(0);
            let stalled_board =
                running_workers_for_lead == 0 && (board_in_progress > 0 || board_ready > 0);
            let stalled = !running
                && (queued_items > 0
                    || (running_workers_for_lead == 0
                        && (actionable_unreviewed > 0 || stalled_board)));
            Some(json!({
                "project_path": proj,
                "conversation_id": conv_id,
                "running": running,
                "running_workers": running_workers_for_lead,
                "unreviewed_worker_results": actionable_unreviewed,
                "historical_unreviewed_worker_results": historical_unreviewed,
                "queued_items": queued_items,
                "board_in_progress_tasks": board_in_progress,
                "board_ready_tasks": board_ready,
                "stalled": stalled,
            }))
        })
        .collect();

    ToolRun::Finished {
        output: json!({
            "captured_at": now_iso(),
            "leads": leads,
            "boards": boards_summary,
            "active_workers": active_workers,
            "dag_heads": dag_heads,
            "dag_task_nodes": dag_nodes,
            "active_jobs_count": active_jobs.len(),
            "active_jobs": active_jobs,
            "channels": {
                "accounts": channel_accounts,
                "outbox_active": outbox_active,
                "outbox_issues": outbox_issues,
            },
            "open_signals_summary": open_signals_summary,
            "open_signals": compact_open_signals,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_watchdog_resolve_signals(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let ids: Vec<String> = args
        .get("signal_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let filter_conv = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_code = args
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_kind = args
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_before_ms = args
        .get("before_iso")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            parse_iso_utc_to_ms(raw).ok_or_else(|| format!("Invalid before_iso timestamp: {raw}"))
        })
        .transpose();
    let filter_before_ms = match filter_before_ms {
        Ok(v) => v,
        Err(msg) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": "invalid_before_iso", "detail": msg})
                    .to_string(),
                is_error: true,
            };
        }
    };
    let has_filter = filter_conv.is_some()
        || filter_code.is_some()
        || filter_kind.is_some()
        || filter_before_ms.is_some();
    if ids.is_empty() && !has_filter {
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "missing_signal_selector",
                "detail": "Provide non-empty signal_ids or at least one filter (conversation_id, code, kind, before_iso).",
            })
            .to_string(),
            is_error: true,
        };
    }
    let resolution = args
        .get("resolution")
        .and_then(Value::as_str)
        .unwrap_or("resolved");
    let mut resolved = Vec::new();
    let mut resolved_set = std::collections::HashSet::new();
    for id in ids {
        let mut closed_any = false;
        // 1. Resolve in `watchdog.signals.v1` (accept both bare `sig:...` key and raw id).
        let live_candidates: Vec<String> = if id.starts_with("sig:") {
            vec![id.clone()]
        } else {
            vec![id.clone(), format!("sig:{id}")]
        };
        for key in live_candidates {
            if let Ok(row) = record_get(cc.storage.client, owner, WATCHDOG_SIGNALS_NAMESPACE, &key)
            {
                if row.get("value").is_some_and(Value::is_object) {
                    let mut doc = row["value"].clone();
                    doc["status"] = json!("resolved");
                    doc["resolution"] = json!(resolution);
                    doc["resolved_at"] = json!(now_iso());
                    if record_put(
                        cc.storage.client,
                        owner,
                        WATCHDOG_SIGNALS_NAMESPACE,
                        &key,
                        doc,
                        row.get("version").and_then(Value::as_u64),
                        &cc.storage.cmd_id(&format!("wd-resolve:{key}")),
                    )
                    .is_ok()
                    {
                        closed_any = true;
                    }
                }
            }
        }
        // 2. Also resolve in `router.watchdog.open.v1` so every signal counted
        // by `count_open_watchdog_signals` can be closed cleanly.
        let open_candidates: Vec<String> = {
            let mut v = vec![owner_prefixed_key(owner, &id)];
            if v[0] != id {
                v.push(id.clone());
            }
            v
        };
        for key in open_candidates {
            if let Ok(row) = record_get(
                cc.storage.client,
                owner,
                WATCHDOG_OPEN_SIGNALS_NAMESPACE,
                &key,
            ) {
                if row.get("value").is_some_and(Value::is_object) {
                    let mut doc = row["value"].clone();
                    doc["status"] = json!("resolved");
                    doc["resolution"] = json!(resolution);
                    doc["resolved_at"] = json!(now_iso());
                    if record_put(
                        cc.storage.client,
                        owner,
                        WATCHDOG_OPEN_SIGNALS_NAMESPACE,
                        &key,
                        doc,
                        row.get("version").and_then(Value::as_u64),
                        &cc.storage.cmd_id(&format!("wd-resolve-open:{key}")),
                    )
                    .is_ok()
                    {
                        closed_any = true;
                    }
                }
            }
        }
        if closed_any && resolved_set.insert(id.clone()) {
            resolved.push(id);
        }
    }

    if has_filter {
        let matches_filter = |val: &Value| -> bool {
            if val["status"].as_str() == Some("resolved") {
                return false;
            }
            if let Some(conv) = filter_conv {
                if signal_conversation_id(val) != Some(conv) {
                    return false;
                }
            }
            if let Some(code) = filter_code {
                if val.get("code").and_then(Value::as_str) != Some(code) {
                    return false;
                }
            }
            if let Some(kind) = filter_kind {
                if val.get("kind").and_then(Value::as_str) != Some(kind) {
                    return false;
                }
            }
            if let Some(before_ms) = filter_before_ms {
                let seen_ms = signal_last_seen_ms(val);
                if seen_ms == 0 || seen_ms > before_ms {
                    return false;
                }
            }
            true
        };
        let namespaces = [
            (
                WATCHDOG_SIGNALS_NAMESPACE,
                "sig:".to_owned(),
                "wd-resolve-batch",
            ),
            (
                WATCHDOG_OPEN_SIGNALS_NAMESPACE,
                format!("{owner}:"),
                "wd-resolve-open-batch",
            ),
        ];
        for (ns, prefix, cmd_prefix) in namespaces {
            if let Ok(rows) = record_list_all(cc.storage.client, owner, ns, Some(&prefix)) {
                for row in rows {
                    let Some(val) = row.get("value").filter(|v| v.is_object()) else {
                        continue;
                    };
                    if ns == WATCHDOG_OPEN_SIGNALS_NAMESPACE
                        && val
                            .get("owner")
                            .and_then(Value::as_u64)
                            .is_some_and(|o| o != owner)
                    {
                        continue;
                    }
                    if !matches_filter(val) {
                        continue;
                    }
                    let Some(key) = row
                        .get("key")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let sig_id = val
                        .get("id")
                        .or_else(|| val.get("signalId"))
                        .and_then(Value::as_str)
                        .unwrap_or(key)
                        .to_owned();
                    let mut doc = val.clone();
                    doc["status"] = json!("resolved");
                    doc["resolution"] = json!(resolution);
                    doc["resolved_at"] = json!(now_iso());
                    if record_put(
                        cc.storage.client,
                        owner,
                        ns,
                        key,
                        doc,
                        row.get("version").and_then(Value::as_u64),
                        &cc.storage.cmd_id(&format!("{cmd_prefix}:{key}")),
                    )
                    .is_ok()
                        && resolved_set.insert(sig_id.clone())
                    {
                        resolved.push(sig_id);
                    }
                }
            }
        }
    }

    ToolRun::Finished {
        output: json!({"ok": true, "resolved_count": resolved.len(), "resolved": resolved})
            .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_watchdog_schedule_recheck(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let delay_min = args
        .get("delay_minutes")
        .or_else(|| args.get("after_minutes"))
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 1440);
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("watchdog recheck");
    let now_ms = now_unix_ms();
    // Round up onto a clean future UTC minute so `once:YYYY-MM-DD HH:MM` is strictly > now.
    let due_at_ms = ((now_ms / 60_000) + delay_min.max(1) + 1) * 60_000;
    let schedule = format_once_schedule_utc(due_at_ms);
    let id = short_id("recheck", &format!("{owner}:{now_ms}:{reason}"));
    let task_id = format!("wd-recheck-{id}");
    let command = format!(
        "[Watchdog Scheduled Recheck]\nReason: {reason}\nRun watchdog_snapshot and verify recovery."
    );
    let now_s = now_iso();
    let rec = json!({
        "id": id,
        "owner": owner,
        "task_id": task_id,
        "target_conv_id": cc.storage.conversation_id,
        "delay_minutes": delay_min,
        "reason": reason,
        "schedule": schedule,
        "scheduled_at": now_s,
        "due_at_ms": due_at_ms,
        "status": "scheduled",
    });

    // Call real `scheduler.task.create` with canonical `once:YYYY-MM-DD HH:MM`,
    // `target_conv_id`, and `command`.
    let sched_payload = json!({
        "user_id": owner,
        "task_id": task_id,
        "name": format!("Watchdog recheck: {reason}"),
        "schedule": schedule,
        "task_type": "prompt",
        "target_conv_id": cc.storage.conversation_id,
        "source_conv_id": cc.storage.conversation_id,
        "command": command,
        "description": format!("Watchdog scheduled recheck: {reason}"),
        "max_executions": 1,
        "enabled": true,
        "created_at": now_s,
        "updated_at": now_s,
    });
    if let Err(err) = cc.storage.client.command(
        "scheduler.task.create",
        sched_payload.as_object(),
        Some(&cc.storage.cmd_id(&format!("wd-recheck-sched:{id}"))),
        None,
    ) {
        return ToolRun::Finished {
            output: format!(
                "Error arming scheduler.task.create for watchdog recheck: {}",
                err.diagnostic()
            ),
            is_error: true,
        };
    }

    // Store rechecks in dedicated `watchdog.rechecks.v1` (NEVER pollute `watchdog.signals.v1`).
    match record_put(
        cc.storage.client,
        owner,
        WATCHDOG_RECHECKS_NAMESPACE,
        &format!("{owner}:{id}"),
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("wd-recheck:{id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "scheduler_armed": true,
                "namespace": WATCHDOG_RECHECKS_NAMESPACE,
                "recheck": rec
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error storing watchdog recheck record: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_watchdog_message(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(conv_id) = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: watchdog_message requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let Some(message) = args
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: watchdog_message requires `message`".into(),
            is_error: true,
        };
    };
    let kind = args.get("kind").and_then(Value::as_str).unwrap_or("notice");
    let id = short_id("wdmsg", &format!("{owner}:{conv_id}:{}", now_unix_ms()));
    let rec = json!({
        "id": id,
        "owner": owner,
        "conversation_id": conv_id.trim(),
        "kind": kind,
        "message": message,
        "created_at": now_iso(),
        "status": "pending",
    });
    // Store watchdog messages in dedicated `watchdog.messages.v1` (NEVER pollute `watchdog.signals.v1`).
    match record_put(
        cc.storage.client,
        owner,
        WATCHDOG_MESSAGES_NAMESPACE,
        &format!("{owner}:msg:{id}"),
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("wd-msg:{id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "namespace": WATCHDOG_MESSAGES_NAMESPACE,
                "queued": rec
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error recording watchdog message: {err}"),
            is_error: true,
        },
    }
}

// ── Live Watchdog Signal Producer & Turn-Boundary Message Drain ──────────────

/// Ephemeral automated probe / live-E2E test conversation IDs that should not
/// accumulate permanent Watchdog alert backlogs.
pub(crate) fn is_ephemeral_probe_conversation_id(conversation_id: &str) -> bool {
    let lower = conversation_id.trim().to_ascii_lowercase();
    lower.starts_with("live-e2e-")
        || lower.starts_with("probe-")
        || lower.starts_with("ag-auto-")
        || lower.starts_with("ag-live-")
        || lower.starts_with("ag-prev-")
        || lower.starts_with("codex-live-verify-")
}

/// Emit a structured open fault signal into `watchdog.signals.v1` when a turn,
/// provider route, billing gate, or outbox delivery fails. Deduplicated by
/// `(kind, conversation_id, code)` so repeated faults update in place cleanly.
pub(crate) fn emit_watchdog_fault_signal(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    kind: &str,
    conversation_id: &str,
    code: &str,
    detail: &str,
) {
    if owner == 0
        || conversation_id.is_empty()
        || (matches!(kind, "turn_failure" | "embedded_turn_failure")
            && is_ephemeral_probe_conversation_id(conversation_id))
    {
        return;
    }
    let key = format!(
        "sig:{kind}:{}",
        &sha256_hex(format!("{owner}:{conversation_id}:{code}").as_bytes())[..16]
    );
    let existing = record_get(client, owner, WATCHDOG_SIGNALS_NAMESPACE, &key).ok();
    let prev_count = existing
        .as_ref()
        .and_then(|r| r["value"]["occurrences"].as_u64())
        .unwrap_or(0);
    let expected_ver = existing.as_ref().and_then(|r| r["version"].as_u64());
    let doc = json!({
        "id": key,
        "kind": kind,
        "conversation_id": conversation_id,
        "code": code,
        "detail": detail.chars().take(600).collect::<String>(),
        "status": "open",
        "occurrences": prev_count.saturating_add(1),
        "last_seen_at": now_iso(),
        "last_seen_ms": now_unix_ms(),
    });
    let cmd_id = format!("wd-fault:{key}:{}", now_unix_ms());
    let _ = record_put(
        client,
        owner,
        WATCHDOG_SIGNALS_NAMESPACE,
        &key,
        doc,
        expected_ver,
        &cmd_id,
    );
}

/// Event-driven convergence: when a conversation subsequently completes a Turn
/// successfully, automatically resolve its open turn/attempt failure signals in
/// both `watchdog.signals.v1` and `router.watchdog.open.v1` (exact invalidation,
/// zero TTL heuristics).
pub(crate) fn auto_resolve_conversation_fault_signals(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    conversation_id: &str,
    resolution: &str,
) -> usize {
    if owner == 0 || conversation_id.is_empty() {
        return 0;
    }
    let mut closed = 0usize;
    let resolved_at = now_iso();
    let now_ms = now_unix_ms();
    let namespaces = [
        (
            WATCHDOG_SIGNALS_NAMESPACE,
            "sig:".to_owned(),
            "wd-auto-resolve",
        ),
        (
            WATCHDOG_OPEN_SIGNALS_NAMESPACE,
            format!("{owner}:"),
            "wd-auto-resolve-open",
        ),
    ];
    for (ns, prefix, cmd_prefix) in namespaces {
        let Ok(rows) = record_list_all(client, owner, ns, Some(&prefix)) else {
            continue;
        };
        for row in rows {
            let Some(val) = row.get("value").filter(|v| v.is_object()) else {
                continue;
            };
            if val["status"].as_str() == Some("resolved") {
                continue;
            }
            if ns == WATCHDOG_OPEN_SIGNALS_NAMESPACE
                && val
                    .get("owner")
                    .and_then(Value::as_u64)
                    .is_some_and(|o| o != owner)
            {
                continue;
            }
            if signal_conversation_id(val) != Some(conversation_id) {
                continue;
            }
            if !is_conversation_turn_fault_signal(val) {
                continue;
            }
            let Some(key) = row
                .get("key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let mut doc = val.clone();
            doc["status"] = json!("resolved");
            doc["resolution"] = json!(resolution);
            doc["resolved_at"] = json!(resolved_at);
            doc["resolved_by"] = json!("auto_turn_recovery");
            if record_put(
                client,
                owner,
                ns,
                key,
                doc,
                row.get("version").and_then(Value::as_u64),
                &format!("{cmd_prefix}:{key}:{now_ms}"),
            )
            .is_ok()
            {
                closed += 1;
            }
        }
    }
    closed
}

/// Record the latest completed Watchdog review watermark in `watchdog.meta.v1`
/// so periodic `router_watchdog_review` sweeps skip redundant wakes when no
/// signal has appeared or recurred since the Watchdog's last completed review.
pub(crate) fn record_watchdog_review_watermark(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    conversation_id: &str,
    turn_id: &str,
) {
    if owner == 0 || conversation_id.is_empty() {
        return;
    }
    let key = format!("{owner}:last_review");
    let existing = record_get(client, owner, WATCHDOG_META_NAMESPACE, &key).ok();
    let expected_ver = existing.as_ref().and_then(|r| r["version"].as_u64());
    let now_ms = now_unix_ms();
    let doc = json!({
        "owner": owner,
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "reviewed_at_ms": now_ms,
        "reviewed_at": now_iso(),
    });
    let _ = record_put(
        client,
        owner,
        WATCHDOG_META_NAMESPACE,
        &key,
        doc,
        expected_ver,
        &format!("wd-review-watermark:{owner}:{turn_id}:{now_ms}"),
    );
}

fn drain_watchdog_messages_from_namespace(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    namespace: &str,
    prefix: &str,
    conversation_id: &str,
    out: &mut Vec<String>,
) {
    let Ok(rows) = record_list_all(client, owner, namespace, Some(prefix)) else {
        return;
    };
    for row in rows {
        let Some(val) = row.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        if val["status"].as_str() != Some("pending") {
            continue;
        }
        if val["conversation_id"].as_str() != Some(conversation_id) {
            continue;
        }
        let msg = val["message"].as_str().unwrap_or("").trim();
        let kind = val["kind"].as_str().unwrap_or("notice");
        let id = val["id"].as_str().unwrap_or("");
        let row_key = row["key"].as_str().unwrap_or("");
        if !msg.is_empty() {
            out.push(format!("- [{kind}] {msg}"));
        }
        if !row_key.is_empty() {
            let mut updated = val.clone();
            updated["status"] = json!("delivered");
            updated["delivered_at"] = json!(now_iso());
            let _ = record_put(
                client,
                owner,
                namespace,
                row_key,
                updated,
                row.get("version").and_then(Value::as_u64),
                &format!("wd-msg-deliver:{id}:{}", now_unix_ms()),
            );
        }
    }
}

/// Drain pending `watchdog_message` advisories queued for `conversation_id`,
/// marking them `delivered` and formatting them for Layer 4 tail injection
/// (preserving Layer 1–3 KV prefix cache invariance).
pub(crate) fn drain_pending_watchdog_messages(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    conversation_id: &str,
) -> Option<String> {
    if owner == 0 || conversation_id.is_empty() {
        return None;
    }
    let mut delivered_lines = Vec::new();
    // Primary canonical namespace `watchdog.messages.v1`.
    drain_watchdog_messages_from_namespace(
        client,
        owner,
        WATCHDOG_MESSAGES_NAMESPACE,
        &format!("{owner}:msg:"),
        conversation_id,
        &mut delivered_lines,
    );
    // Legacy read-fallback drain for any pre-migration messages in `watchdog.signals.v1`.
    drain_watchdog_messages_from_namespace(
        client,
        owner,
        WATCHDOG_SIGNALS_NAMESPACE,
        "msg:",
        conversation_id,
        &mut delivered_lines,
    );
    if delivered_lines.is_empty() {
        None
    } else {
        Some(format!(
            "<watchdog_advisory>\nNonhuman health advisories from Watchdog (informational, carries no new authority):\n{}\n</watchdog_advisory>",
            delivered_lines.join("\n")
        ))
    }
}

pub(super) fn tool_watchdog_notify_router(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(summary) = args
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: watchdog_notify_router requires `summary`".into(),
            is_error: true,
        };
    };
    let Some(root) = cc.data_root else {
        return ToolRun::Finished {
            output: "Error: data_root unavailable for Global Router lookup".into(),
            is_error: true,
        };
    };
    let home = router_home_path(root, owner);
    let row = match record_get(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &home),
    ) {
        Ok(r) if r["value"]["conversationId"].is_string() => r,
        _ => {
            return ToolRun::Finished {
                output: "Error: Global Router conversation binding not found".into(),
                is_error: true,
            }
        }
    };
    let router_conv = row["value"]["conversationId"].as_str().unwrap_or("");
    let model = resolve_conversation_model(cc.storage.client, owner, router_conv, None, Some(root))
        .unwrap_or_else(|| "default".to_owned());
    let subject = args
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("Watchdog Anomaly Notice");
    let severity = args
        .get("severity")
        .and_then(Value::as_str)
        .unwrap_or("warning");
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!("global_router_l0"));
    cfg.insert("projectPath".into(), json!(home));
    cfg.insert("workspace".into(), json!(home));
    if let Some(rev) = row.get("version").and_then(Value::as_u64) {
        cfg.insert("coordinatorBindingRevision".into(), json!(rev));
    }
    let text = format!("[Watchdog Notice · severity={severity}]\nSubject: {subject}\n\n{summary}");
    match enqueue_or_steer_live_turn(
        cc.storage.client,
        owner,
        router_conv,
        &text,
        "virtual_user",
        cfg,
        None,
        None,
        false,
        true,
        "peer_msg",
        &cc.storage.cmd_id("wd-notify-router"),
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "router_conversation_id": router_conv,
                "delivery": res["delivery"],
                "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                "queue_id": res["queue_id"],
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error notifying Global Router: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_watchdog_configure_review(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let tasks = cc
        .storage
        .client
        .query(
            "scheduler.task.list",
            json!({"user_id": owner}).as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let Some(task) = tasks.into_iter().find(|t| {
        matches!(
            t["system_key"].as_str(),
            Some("router-watchdog-review" | "router_watchdog_review")
        )
    }) else {
        return ToolRun::Finished {
            output: json!({"ok": false, "error": "watchdog_review_task_not_found"}).to_string(),
            is_error: true,
        };
    };
    let Some(task_id) = task["id"].as_str() else {
        return ToolRun::Finished {
            output: "Error: watchdog task missing id".into(),
            is_error: true,
        };
    };
    let mut payload = Map::new();
    payload.insert("task_id".into(), json!(task_id));
    payload.insert("user_id".into(), json!(owner));
    if let Some(s) = args.get("schedule").and_then(Value::as_str) {
        payload.insert("schedule".into(), json!(s));
    }
    if let Some(e) = args.get("enabled").and_then(Value::as_bool) {
        payload.insert("enabled".into(), json!(e));
    }
    match cc.storage.client.command(
        "scheduler.task.update",
        Some(&payload),
        Some(&cc.storage.cmd_id("wd-cfg-review")),
        None,
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({"ok": true, "task_id": task_id, "result": res}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!(
                "Error updating watchdog review schedule: {}",
                err.diagnostic()
            ),
            is_error: true,
        },
    }
}

pub(super) fn tool_resume_stalled_continuation(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if !matches!(cc.role, SessionRole::Watchdog | SessionRole::GlobalRouterL0) {
        return ToolRun::RefusedBeforeEntry {
            reason: "resume_stalled_continuation requires Watchdog or GlobalRouterL0".into(),
        };
    }
    let owner = cc.storage.owner_user_id;
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("stalled_lead_resume");
    let conv_id = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let proj = args.get("project_path").and_then(Value::as_str)?;
            record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(owner, proj),
            )
            .ok()
            .and_then(|r| r["value"]["conversationId"].as_str().map(str::to_owned))
        });
    let Some(conv_id) = conv_id.filter(|s| !s.is_empty()) else {
        return ToolRun::Finished {
            output: "Error: resume_stalled_continuation requires `conversation_id` or bound `project_path`".into(),
            is_error: true,
        };
    };
    if let Err(detail) = check_owner_standing_delegation(cc.data_root, owner) {
        append_owner_delegation_audit(
            cc,
            "resume_stalled_continuation",
            &conv_id,
            reason,
            "refused_delegation_revoked",
            json!({}),
        );
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "owner_delegation_revoked",
                "conversation_id": conv_id,
                "detail": detail,
            })
            .to_string(),
            is_error: true,
        };
    }
    let active_jobs = match list_active_conversation_jobs(cc.storage.client, owner, Some(&conv_id))
    {
        Ok(jobs) => jobs,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error checking active jobs for conversation {conv_id}: {err}"),
                is_error: true,
            };
        }
    };
    if !active_jobs.is_empty() {
        append_owner_delegation_audit(
            cc,
            "resume_stalled_continuation",
            &conv_id,
            reason,
            "skipped_already_running",
            json!({}),
        );
        return ToolRun::Finished {
            output: json!({"ok": false, "skipped": "already_running", "conversation_id": conv_id})
                .to_string(),
            is_error: false,
        };
    }
    let doc = read_conversation_doc(cc.storage.client, owner, &conv_id, false).ok();
    let stored_proj = doc
        .as_ref()
        .and_then(|d| d.get("settings").or_else(|| d["metadata"].get("settings")))
        .and_then(|s| s.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            args.get("project_path")
                .or_else(|| args.get("projectPath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let proj = if stored_proj.is_empty() {
        String::new()
    } else {
        normalize_project_path(&stored_proj)
    };
    let role = if cc
        .data_root
        .is_some_and(|r| proj == router_home_path(r, owner))
    {
        "global_router_l0"
    } else if cc
        .data_root
        .is_some_and(|r| proj == watchdog_home_path(r, owner))
    {
        "watchdog"
    } else {
        "project_coordinator_l1"
    };
    let model = resolve_conversation_model(cc.storage.client, owner, &conv_id, None, cc.data_root)
        .unwrap_or_else(|| "default".to_owned());
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!(role));
    let effective_proj = if !stored_proj.is_empty() {
        &stored_proj
    } else {
        &proj
    };
    if !effective_proj.is_empty() {
        cfg.insert("projectPath".into(), json!(effective_proj));
        cfg.insert("workspace".into(), json!(effective_proj));
        if let Ok(row) = record_get(
            cc.storage.client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, effective_proj),
        )
        .or_else(|_| {
            record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(owner, &proj),
            )
        }) {
            if let Some(rev) = row.get("version").and_then(Value::as_u64) {
                cfg.insert("coordinatorBindingRevision".into(), json!(rev));
            }
        }
    }
    let text = format!(
        "[Watchdog Stalled-Lead Resume]\nReason: {reason}\nInspect active work (`conversations_snapshot(active_only=true)` / `get_project_workers`) and your task board (`update_task_progress`), review any completed Worker results, or fan out all independent ready tasks in parallel."
    );
    let resume_cmd = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|idem| format!("wd-resume:{conv_id}:{idem}"))
        .unwrap_or_else(|| cc.storage.cmd_id(&format!("wd-resume:{conv_id}")));
    match enqueue_live_turn(
        cc.storage.client,
        owner,
        &conv_id,
        &text,
        "virtual_user",
        cfg,
        None,
        None,
        false,
        true,
        &resume_cmd,
    ) {
        Ok(res) => {
            append_owner_delegation_audit(
                cc,
                "resume_stalled_continuation",
                &conv_id,
                reason,
                "resumed",
                json!({"attemptId": res["attempt"]["attemptId"]}),
            );
            ToolRun::Finished {
                output: json!({"ok": true, "resumed_conversation_id": conv_id, "attempt_id": res["attempt"]["attemptId"]}).to_string(),
                is_error: false,
            }
        }
        Err(err) => {
            append_owner_delegation_audit(
                cc,
                "resume_stalled_continuation",
                &conv_id,
                reason,
                "error",
                json!({"detail": err}),
            );
            ToolRun::Finished {
                output: format!("Error resuming stalled lead {conv_id}: {err}"),
                is_error: true,
            }
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::engine::tools::StorageToolContext;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    static RCW_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
    const RCW_SECRET: &[u8] = b"rcw-unit-test-secret-0123456789abcdef";

    struct RcwDb {
        root: PathBuf,
        lease: Option<std::os::unix::net::UnixStream>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner_id: u64,
    }

    impl RcwDb {
        fn start(label: &str, owner_id: u64) -> Self {
            use tofu_db::daemon::{serve_supervised, DaemonConfig};
            use tofu_db::engine::Engine;

            let seq = RCW_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("tofu-rcw-{label}-{}-{seq}", std::process::id()));
            let db_dir = root.join("db");
            std::fs::create_dir_all(&root).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner_id, Some(1), &mut RCW_SECRET.to_vec()).unwrap();
            let (lease, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            let (ready, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                root,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
                owner_id,
            }
        }

        fn client(&self) -> Arc<tofu_storage_client::StorageV2Client> {
            use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    RCW_SECRET,
                    self.owner_id,
                    Some(1),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for RcwDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn channel_role_gate_timestamps_and_fault_signal_classification_invariants() {
        // Role gate matrix.
        assert_eq!(
            channel_role_gate(SessionRole::GlobalRouterL0, false),
            Ok(false)
        );
        assert_eq!(
            channel_role_gate(SessionRole::GlobalRouterL0, true),
            Ok(false)
        );
        assert_eq!(
            channel_role_gate(SessionRole::Unspecified, false),
            Ok(false)
        );
        assert_eq!(
            channel_role_gate(SessionRole::ProjectCoordinatorL1, true),
            Ok(true)
        );
        assert_eq!(
            channel_role_gate(SessionRole::AttendedCoordinator, true),
            Ok(true)
        );

        let ToolRun::RefusedBeforeEntry { reason } =
            channel_role_gate(SessionRole::ProjectCoordinatorL1, false).unwrap_err()
        else {
            panic!("L1 must not read/configure channels");
        };
        assert!(reason.contains("only GlobalRouterL0"), "{reason}");

        for blocked in [SessionRole::TaskWorkerL2, SessionRole::Watchdog] {
            for is_send in [false, true] {
                let ToolRun::RefusedBeforeEntry { reason } =
                    channel_role_gate(blocked, is_send).unwrap_err()
                else {
                    panic!("{blocked:?} must be refused channel access");
                };
                assert!(
                    reason.contains("not permitted to access external channels"),
                    "{reason}"
                );
            }
        }

        // ISO UTC parsing, timestamp coercion (seconds vs ms vs float), and once-schedule format.
        let ts_ms = parse_iso_utc_to_ms("2026-12-14T01:02:03.45Z").unwrap();
        assert_eq!(ts_ms % 1000, 450);
        assert_eq!(format_once_schedule_utc(ts_ms), "once:2026-12-14 01:02");
        assert_eq!(parse_iso_utc_to_ms(""), None);
        assert_eq!(parse_iso_utc_to_ms("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_to_ms("2026-12-01T25:00:00Z"), None);

        assert_eq!(parse_timestamp_value_to_ms(Some(&json!(0))), None);
        assert_eq!(
            parse_timestamp_value_to_ms(Some(&json!(1_700_000_000u64))),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            parse_timestamp_value_to_ms(Some(&json!(1_700_000_000_123u64))),
            Some(1_700_000_000_123)
        );
        assert_eq!(
            parse_timestamp_value_to_ms(Some(&json!(1_700_000_000.5))),
            Some(1_700_000_000_500)
        );

        // Signal classification: turn faults auto-resolve; channel/outbox/storage faults NEVER auto-close!
        assert!(is_conversation_turn_fault_signal(
            &json!({"kind": "turn_failure"})
        ));
        assert!(is_conversation_turn_fault_signal(
            &json!({"kind": "provider_failure"})
        ));
        assert!(!is_conversation_turn_fault_signal(
            &json!({"kind": "channel_outbox_stall"})
        ));
        assert!(!is_conversation_turn_fault_signal(
            &json!({"kind": "storage_fault"})
        ));
        assert!(!is_conversation_turn_fault_signal(
            &json!({"kind": "custom", "code": "outbox_error"})
        ));

        assert_eq!(
            signal_conversation_id(&json!({"targetConversationId": " conv-9 "})),
            Some("conv-9")
        );
        assert_eq!(
            signal_last_seen_ms(&json!({"updatedAtMs": 1_700_000_123_456u64})),
            1_700_000_123_456
        );
        let projected = compact_signal_projection(&json!({
            "id": "sig-1",
            "kind": "turn_failure",
            "ignoredExtra": "dropped",
            "detail": Value::Null
        }));
        assert_eq!(projected["id"], "sig-1");
        assert_eq!(projected["kind"], "turn_failure");
        assert!(projected.get("ignoredExtra").is_none());
        assert!(projected.get("detail").is_none());
    }

    #[test]
    fn portfolio_instructions_and_watchdog_fault_auto_resolve_preserve_channel_faults() {
        let db = RcwDb::start("ops", 7);
        let client = db.client();

        let storage_ok = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-router-1",
            task_id: "t-rcw-1",
            turn_id: "turn-rcw-1",
            call_id: "c-rcw-1",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc_l0 = CoordinationContext {
            storage: &storage_ok,
            workspace: &db.root,
            data_root: Some(&db.root),
            role: SessionRole::GlobalRouterL0,
            registry: None,
            human_gates: None,
            bound_project_path: None,
            channel_outbox_wake: None,
        };

        // Owner mismatch refuses router/channel/watchdog tools before entry.
        let storage_wrong = StorageToolContext {
            client: &client,
            owner_user_id: 99,
            conversation_id: "conv-router-1",
            task_id: "t-rcw-1",
            turn_id: "turn-rcw-1",
            call_id: "c-wrong",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc_wrong = CoordinationContext {
            storage: &storage_wrong,
            workspace: &db.root,
            data_root: Some(&db.root),
            role: SessionRole::GlobalRouterL0,
            registry: None,
            human_gates: None,
            bound_project_path: None,
            channel_outbox_wake: None,
        };
        for run in [
            tool_router_portfolio(&cc_wrong, &json!({})),
            tool_router_instruction_create(&cc_wrong, &json!({"text": "x"})),
            tool_channel_threads(&cc_wrong, &json!({})),
            tool_watchdog_snapshot(&cc_wrong),
            tool_watchdog_notify_router(&cc_wrong, &json!({"message": "hi"})),
        ] {
            match run {
                ToolRun::RefusedBeforeEntry { reason } => {
                    assert!(reason.contains("owner_scope_mismatch"), "{reason}");
                }
                other => panic!("expected owner refusal, got: {other:?}"),
            }
        }

        // 1. Router portfolio upsert -> list -> unsupported action refusal.
        let ToolRun::Finished {
            output: up_out,
            is_error: false,
        } = tool_router_portfolio(
            &cc_l0,
            &json!({
                "action": "upsert",
                "opportunity_id": "opp-1",
                "title": "Coverage hardening",
                "state": "active",
                "summary": "Eliminate sleeps and test core modules"
            }),
        )
        else {
            panic!("portfolio upsert must succeed");
        };
        assert!(up_out.contains("Coverage hardening"), "{up_out}");

        let ToolRun::Finished {
            output: list_out,
            is_error: false,
        } = tool_router_portfolio(&cc_l0, &json!({"action": "list"}))
        else {
            panic!("portfolio list must succeed");
        };
        let list_val: Value = serde_json::from_str(&list_out).unwrap();
        assert_eq!(list_val["count"], 1);

        let ToolRun::Finished {
            output: bad_act,
            is_error: true,
        } = tool_router_portfolio(&cc_l0, &json!({"action": "drop_table"}))
        else {
            panic!("unsupported portfolio action must fail");
        };
        assert!(
            bad_act.contains("unsupported router_portfolio action"),
            "{bad_act}"
        );

        // 2. Standing instructions: validation refusal -> create -> list -> cancel -> filter!
        let ToolRun::Finished {
            output: bad_instr,
            is_error: true,
        } = tool_router_instruction_create(&cc_l0, &json!({}))
        else {
            panic!("missing instruction text must fail");
        };
        assert!(
            bad_instr.contains("requires `trigger` and `action`"),
            "{bad_instr}"
        );

        let ToolRun::Finished {
            output: cr_out,
            is_error: false,
        } = tool_router_instruction_create(
            &cc_l0,
            &json!({"trigger": "nightly CI fails", "action": "alert owner"}),
        )
        else {
            panic!("instruction create must succeed");
        };
        let cr_val: Value = serde_json::from_str(&cr_out).unwrap();
        let instr_id = cr_val["instruction_id"].as_str().unwrap().to_owned();
        assert_eq!(
            cr_val["instruction"]["text"],
            "When nightly CI fails: alert owner"
        );

        let ToolRun::Finished {
            output: il_active,
            is_error: false,
        } = tool_router_instruction_list(&cc_l0, &json!({}))
        else {
            panic!("instruction list must succeed");
        };
        assert!(il_active.contains(&instr_id), "{il_active}");

        let ToolRun::Finished {
            output: cancel_out,
            is_error: false,
        } = tool_router_instruction_cancel(&cc_l0, &json!({"instruction_id": instr_id}))
        else {
            panic!("instruction cancel must succeed");
        };
        assert!(cancel_out.contains("\"ok\":true"), "{cancel_out}");

        let ToolRun::Finished {
            output: il_after,
            is_error: false,
        } = tool_router_instruction_list(&cc_l0, &json!({"include_cancelled": false}))
        else {
            panic!("instruction list after cancel must succeed");
        };
        assert!(
            !il_after.contains(&instr_id),
            "cancelled instruction must be hidden by default: {il_after}"
        );
        let ToolRun::Finished {
            output: il_all,
            is_error: false,
        } = tool_router_instruction_list(&cc_l0, &json!({"include_cancelled": true}))
        else {
            panic!("instruction list include_cancelled must succeed");
        };
        assert!(il_all.contains(&instr_id), "{il_all}");

        // 3. Watchdog fault signals: emit both a turn fault and a channel outbox fault for the same conv;
        //    `auto_resolve_conversation_fault_signals` closes ONLY the turn fault!
        emit_watchdog_fault_signal(
            &client,
            7,
            "turn_failure",
            "conv-fault-1",
            "provider_timeout",
            "Round 1 timed out",
        );
        emit_watchdog_fault_signal(
            &client,
            7,
            "channel_outbox_stall",
            "conv-fault-1",
            "outbox_error",
            "Telegram outbox stuck",
        );

        let resolved_count =
            auto_resolve_conversation_fault_signals(&client, 7, "conv-fault-1", "turn_succeeded");
        assert_eq!(
            resolved_count, 1,
            "must auto-resolve only the turn fault and never the channel outbox fault"
        );

        // Snapshot still reports the unresolved channel outbox fault!
        let ToolRun::Finished {
            output: snap_out,
            is_error: false,
        } = tool_watchdog_snapshot(&cc_l0)
        else {
            panic!("watchdog_snapshot must succeed");
        };
        assert!(snap_out.contains("channel_outbox_stall"), "{snap_out}");

        // Watermark recording, advisory message drain (delivered once!), and router notify roundtrip.
        record_watchdog_review_watermark(&client, 7, "conv-wd-1", "attempt-1");
        let ToolRun::Finished {
            output: msg_out,
            is_error: false,
        } = tool_watchdog_message(
            &cc_l0,
            &json!({
                "conversation_id": "conv-router-1",
                "message": "Outbox needs attention",
                "kind": "warning"
            }),
        )
        else {
            panic!("watchdog_message must succeed");
        };
        assert!(msg_out.contains("\"ok\":true"), "{msg_out}");

        let advisory = drain_pending_watchdog_messages(&client, 7, "conv-router-1")
            .expect("pending advisory must drain once");
        assert!(advisory.contains("Outbox needs attention"), "{advisory}");
        assert_eq!(
            drain_pending_watchdog_messages(&client, 7, "conv-router-1"),
            None,
            "delivered advisory must not drain a second time"
        );

        // Without a Global Router binding, `watchdog_notify_router` fails closed.
        let ToolRun::Finished {
            output: no_bind,
            is_error: true,
        } = tool_watchdog_notify_router(
            &cc_l0,
            &json!({"summary": "Escalated outbox stall", "severity": "warning"}),
        )
        else {
            panic!("watchdog_notify_router without binding must fail");
        };
        assert!(
            no_bind.contains("Global Router conversation binding not found"),
            "{no_bind}"
        );

        // Once the owner's Global Router conversation and binding exist, `watchdog_notify_router` delivers cleanly.
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": "conv-router-1",
                    "user_id": 7,
                    "title": "Global Router",
                    "created_at": 1_700_000_000_000u64,
                    "settings": {"model": "test-model"},
                })
                .as_object(),
                Some("create-conv-router-1"),
                None,
            )
            .unwrap();
        let router_home = router_home_path(&db.root, 7);
        record_put(
            &client,
            7,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(7, &router_home),
            json!({
                "conversationId": "conv-router-1",
                "ownerUserId": 7,
                "projectPath": router_home,
                "role": "global_router_l0"
            }),
            Some(0),
            "seed-router-binding-rcw",
        )
        .unwrap();
        let ToolRun::Finished {
            output: notify_out,
            is_error: false,
        } = tool_watchdog_notify_router(
            &cc_l0,
            &json!({"summary": "Escalated outbox stall", "severity": "warning"}),
        )
        else {
            panic!("watchdog_notify_router must succeed");
        };
        assert!(notify_out.contains("\"ok\":true"), "{notify_out}");
    }

    #[test]
    fn emit_watchdog_fault_signal_skips_ephemeral_probe_conversations() {
        assert!(is_ephemeral_probe_conversation_id("live-e2e-1765700000"));
        assert!(is_ephemeral_probe_conversation_id("probe-smoke-1"));
        assert!(is_ephemeral_probe_conversation_id("ag-auto-99"));
        assert!(is_ephemeral_probe_conversation_id("codex-live-verify-42"));
        assert!(!is_ephemeral_probe_conversation_id("coordinator-3f091eb9"));
        assert!(!is_ephemeral_probe_conversation_id("worker-abcd1234"));

        let db = RcwDb::start("ephemeral-probe-filter", 7);
        let client = db.client();
        emit_watchdog_fault_signal(
            &client,
            7,
            "turn_failure",
            "live-e2e-ephemeral-1",
            "upstream_error",
            "simulated probe error",
        );
        emit_watchdog_fault_signal(
            &client,
            7,
            "turn_failure",
            "worker-real-1",
            "upstream_error",
            "real worker error",
        );
        let rows = record_list_all(&client, 7, WATCHDOG_SIGNALS_NAMESPACE, Some("sig:")).unwrap();
        assert_eq!(rows.len(), 1, "only real worker signal should be stored");
        assert_eq!(rows[0]["value"]["conversation_id"], "worker-real-1");
    }
}
