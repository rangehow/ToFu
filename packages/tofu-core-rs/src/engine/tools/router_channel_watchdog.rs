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
    binding_key, enqueue_live_turn, normalize_project_path, now_iso, now_unix_ms,
    read_conversation_doc, record_get, record_list, record_put, resolve_conversation_model,
    router_home_path, sha256_hex, short_id, watchdog_home_path, CoordinationContext,
    COORDINATION_BINDING_NAMESPACE, WORKER_ASSIGNMENT_NAMESPACE,
};
use super::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

const INSTRUCTION_NAMESPACE: &str = "router.instruction.v1";
const PORTFOLIO_NAMESPACE: &str = "router.portfolio.opportunity.v1";
const CHANNELS_NAMESPACE: &str = "channels.v1";
const WATCHDOG_SIGNALS_NAMESPACE: &str = "watchdog.signals.v1";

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
    let rows = match record_list(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
        200,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading router projects: {err}"),
                is_error: true,
            }
        }
    };
    let workers = record_list(
        cc.storage.client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        None,
        200,
    )
    .unwrap_or_default();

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
        let lifecycle = val
            .get("lifecycleState")
            .and_then(Value::as_str)
            .unwrap_or("active");
        if lifecycle == "archived" && !include_archived {
            continue;
        }
        let active_workers = workers
            .iter()
            .filter(|w| {
                w["value"]["project_path"].as_str() == Some(proj)
                    && matches!(w["value"]["status"].as_str(), Some("running" | "pending"))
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

    match action {
        "get" => {
            let norm = normalize_project_path(raw_path);
            let key = binding_key(owner, &norm);
            match record_get(cc.storage.client, owner, COORDINATION_BINDING_NAMESPACE, &key) {
                Ok(row) if row.get("value").is_some_and(Value::is_object) => {
                    let conv_id = row["value"]["conversationId"].as_str().unwrap_or("");
                    let conv = read_conversation_doc(cc.storage.client, owner, conv_id, false).ok();
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "project_path": norm,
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
            if let Ok(existing) = record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &key,
            ) {
                if existing.get("value").is_some_and(Value::is_object) {
                    return ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "already_registered": true,
                            "project_path": norm,
                            "conversation_id": existing["value"]["conversationId"],
                            "binding_revision": existing.get("version"),
                        })
                        .to_string(),
                        is_error: false,
                    };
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
                        "Error creating project coordinator conversation: [{}] {}",
                        err.code, err.message
                    ),
                    is_error: true,
                };
            }
            let binding_val = json!({
                "user_id": owner,
                "projectPath": norm,
                "conversationId": conv_id,
                "lifecycleState": "active",
            });
            match record_put(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &key,
                binding_val,
                Some(0),
                &cc.storage.cmd_id(&format!("router-proj-bind:{conv_id}")),
            ) {
                Ok(receipt) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": action,
                        "project_path": norm,
                        "conversation_id": conv_id,
                        "title": title,
                        "binding_revision": receipt.get("version"),
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error binding project coordinator: {err}"),
                    is_error: true,
                },
            }
        }
        "update_defaults" | "configure_router" => {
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
            let mut patch = Map::new();
            for (arg_k, set_k) in [
                ("model", "model"),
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
                    patch.insert(set_k.into(), json!(v));
                }
            }
            let upd = json!({
                "conv_id": conv_id,
                "user_id": owner,
                "settings_patch": Value::Object(patch.clone()),
            });
            match cc.storage.client.command(
                "conversation.settings.update",
                upd.as_object(),
                Some(&cc.storage.cmd_id(&format!("router-proj-cfg:{conv_id}"))),
                None,
            ) {
                Ok(_) => ToolRun::Finished {
                    output: json!({"ok": true, "project_path": norm, "conversation_id": conv_id, "updated": patch}).to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error updating project settings: [{}] {}", err.code, err.message),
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
            let mut val = row["value"].clone();
            val["lifecycleState"] = json!(next_state);
            val["updatedAt"] = json!(now_iso());
            if let Some(reason) = args.get("reason").and_then(Value::as_str) {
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
                Ok(_) => ToolRun::Finished {
                    output: json!({"ok": true, "project_path": norm, "status": next_state})
                        .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error updating project lifecycle: {err}"),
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
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: target project binding has no Coordinator conversationId".into(),
            is_error: true,
        };
    };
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
    let source_turn = args.get("source_turn_id").and_then(Value::as_str);
    let source_steer = args.get("source_steer_id").and_then(Value::as_str);
    let instruction_id = args.get("instruction_id").and_then(Value::as_str);
    let answers_q = args.get("answers_question_id").and_then(Value::as_str);

    if owner_excerpt.is_none() && note.is_none() && instruction_id.is_none() {
        return ToolRun::Finished {
            output: "Error: route_to_project requires `owner_excerpt`, `note`, or `instruction_id`"
                .into(),
            is_error: true,
        };
    }

    let mut header_parts = vec![format!(
        "Forwarded from Global Router ({})",
        cc.storage.conversation_id
    )];
    if let Some(tid) = source_turn {
        header_parts.push(format!("source_turn_id={tid}"));
    }
    if let Some(sid) = source_steer {
        header_parts.push(format!("source_steer_id={sid}"));
    }
    if let Some(iid) = instruction_id {
        header_parts.push(format!("instruction_id={iid}"));
    }
    if let Some(qid) = answers_q {
        header_parts.push(format!("answers_question_id={qid}"));
    }
    let mut message = format!("[{}]\n", header_parts.join(" · "));
    if let Some(excerpt) = owner_excerpt {
        message.push_str(&format!("\n{excerpt}\n"));
    }
    if let Some(n) = note {
        message.push_str(&format!("\n[Router Note]\n{n}\n"));
    }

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
    cfg.insert(
        tofu_contracts::coordinator_report::ATTEMPT_SCOPE.into(),
        json!({
            "owner": owner,
            "projectPath": norm,
            "coordinatorId": coord_conv,
            "bindingRevision": binding_rev,
        }),
    );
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
    match enqueue_live_turn(
        cc.storage.client,
        owner,
        coord_conv,
        &message,
        cfg,
        None,
        false,
        false,
        &cmd,
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "project_path": norm,
                "coordinator_conversation_id": coord_conv,
                "turn_id": res["turn"]["turnId"].as_str().or_else(|| res["outputTurn"]["turnId"].as_str()),
                "attempt_id": res["attempt"]["attemptId"],
                "task_id": res["attempt"]["taskId"],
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
    match action {
        "list" => match record_list(cc.storage.client, owner, PORTFOLIO_NAMESPACE, None, 100) {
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
            let existing = record_get(cc.storage.client, owner, PORTFOLIO_NAMESPACE, &opp_id).ok();
            let version = existing
                .as_ref()
                .and_then(|r| r.get("version"))
                .and_then(Value::as_u64);
            let mut doc = existing
                .as_ref()
                .and_then(|r| r.get("value"))
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({"id": opp_id, "created_at": now_iso()}));
            for field in ["project_path", "title", "state", "summary"] {
                if let Some(v) = args.get(field).filter(|v| !v.is_null()) {
                    doc[field] = v.clone();
                }
            }
            doc["updated_at"] = json!(now_iso());
            match record_put(
                cc.storage.client,
                owner,
                PORTFOLIO_NAMESPACE,
                &opp_id,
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
    let Some(trigger) = args
        .get("trigger")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: router_instruction_create requires `trigger`".into(),
            is_error: true,
        };
    };
    let Some(action) = args
        .get("action")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: router_instruction_create requires `action`".into(),
            is_error: true,
        };
    };
    let id = short_id(
        "instr",
        &format!("{}:{}:{}", owner, cc.storage.call_id, now_unix_ms()),
    );
    let rec = json!({
        "id": id,
        "user_id": owner,
        "title": args.get("title").and_then(Value::as_str).unwrap_or(trigger),
        "trigger": trigger,
        "action": action,
        "project_path": args.get("project_path").cloned().unwrap_or(Value::Null),
        "source_turn_id": args.get("source_turn_id").cloned().unwrap_or(Value::Null),
        "status": "active",
        "created_at": now_iso(),
        "updated_at": now_iso(),
    });
    match record_put(
        cc.storage.client,
        owner,
        INSTRUCTION_NAMESPACE,
        &id,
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
    let include_cancelled = args
        .get("include_cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match record_list(
        cc.storage.client,
        cc.storage.owner_user_id,
        INSTRUCTION_NAMESPACE,
        None,
        100,
    ) {
        Ok(rows) => {
            let items: Vec<Value> = rows
                .into_iter()
                .filter_map(|r| r.get("value").cloned())
                .filter(|v| include_cancelled || v["status"].as_str() != Some("cancelled"))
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
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: router_instruction_cancel requires `instruction_id`".into(),
            is_error: true,
        };
    };
    let next_status = match args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("cancel")
    {
        "pause" => "paused",
        "resume" => "active",
        _ => "cancelled",
    };
    let row = match record_get(cc.storage.client, owner, INSTRUCTION_NAMESPACE, id.trim()) {
        Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({"error": "instruction_not_found", "instruction_id": id}).to_string(),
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
    let mut doc = row["value"].clone();
    doc["status"] = json!(next_status);
    doc["updated_at"] = json!(now_iso());
    if let Some(r) = args.get("reason").and_then(Value::as_str) {
        doc["reason"] = json!(r);
    }
    match record_put(
        cc.storage.client,
        owner,
        INSTRUCTION_NAMESPACE,
        id.trim(),
        doc.clone(),
        row.get("version").and_then(Value::as_u64),
        &cc.storage.cmd_id(&format!("instr-{next_status}:{id}")),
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
    let owner = cc.storage.owner_user_id;
    let action = args.get("action").and_then(Value::as_str).unwrap_or("get");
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

    if action == "update" {
        let mut patch = Map::new();
        for (arg_k, set_k) in [
            ("worker_model", "workerModel"),
            ("fast_worker_model", "fastWorkerModel"),
            ("reviewer_model", "reviewerModel"),
            ("worker_thinking_depth", "workerThinkingDepth"),
        ] {
            if let Some(v) = args.get(arg_k).and_then(Value::as_str) {
                patch.insert(set_k.into(), json!(v));
            }
        }
        let upd = json!({"conv_id": target_conv, "user_id": owner, "settings_patch": Value::Object(patch.clone())});
        match cc.storage.client.command(
            "conversation.settings.update",
            upd.as_object(),
            Some(&cc.storage.cmd_id("owner-settings")),
            None,
        ) {
            Ok(_) => ToolRun::Finished {
                output: json!({"ok": true, "updated": patch}).to_string(),
                is_error: false,
            },
            Err(err) => ToolRun::Finished {
                output: format!(
                    "Error updating owner settings: [{}] {}",
                    err.code, err.message
                ),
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

// ── Channel tools ────────────────────────────────────────────────────────────

pub(super) fn tool_channel_threads(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let channel_filter = args.get("channel").and_then(Value::as_str);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100) as usize;
    let rows = match record_list(
        cc.storage.client,
        cc.storage.owner_user_id,
        CHANNELS_NAMESPACE,
        None,
        200,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel threads: {err}"),
                is_error: true,
            }
        }
    };
    let mut threads = Vec::new();
    let mut accounts = Vec::new();
    for row in rows {
        let key = row["key"].as_str().unwrap_or("");
        let val = &row["value"];
        if key.contains("account") {
            accounts.push(json!({"key": key, "value": val}));
        } else if key.contains("thread") {
            if let Some(ch) = channel_filter {
                if !key.contains(ch) && val["channel"].as_str() != Some(ch) {
                    continue;
                }
            }
            threads.push(json!({"key": key, "value": val}));
            if threads.len() >= limit {
                break;
            }
        }
    }
    ToolRun::Finished {
        output: json!({"accounts": accounts, "threads": threads}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_channel_read(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let thread_key = args.get("thread_key").and_then(Value::as_str);
    let event_id = args.get("event_id").and_then(Value::as_str);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 100) as usize;
    let rows = match record_list(cc.storage.client, owner, CHANNELS_NAMESPACE, None, 200) {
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
        if let Some(eid) = event_id {
            if key.contains(eid) || val["event_id"].as_str() == Some(eid) {
                events.push(val.clone());
            }
        } else if let Some(tk) = thread_key {
            if key.contains("event") && (key.contains(tk) || val["thread_key"].as_str() == Some(tk))
            {
                events.push(val.clone());
            }
        } else if key.contains("event") {
            events.push(val.clone());
        }
        if events.len() >= limit {
            break;
        }
    }
    ToolRun::Finished {
        output: json!({"count": events.len(), "events": events}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_channel_send(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(thread_key) = args
        .get("thread_key")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: channel_send requires `thread_key`".into(),
            is_error: true,
        };
    };
    let Some(text) = args
        .get("text")
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: channel_send requires `text`".into(),
            is_error: true,
        };
    };
    let item_id = short_id(
        "outbox",
        &format!(
            "{owner}:{thread_key}:{}",
            args.get("idempotency_key")
                .and_then(Value::as_str)
                .unwrap_or(cc.storage.call_id)
        ),
    );
    let key = format!("outbox:{owner}:{item_id}");
    let require_approval = args
        .get("require_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = if require_approval {
        "awaiting_approval"
    } else {
        "pending"
    };
    let rec = json!({
        "id": item_id,
        "user_id": owner,
        "thread_key": thread_key,
        "text": text,
        "reply_to_event_id": args.get("reply_to_event_id").cloned().unwrap_or(Value::Null),
        "status": status,
        "created_at": now_iso(),
        "created_at_ms": now_unix_ms(),
        "source_conversation_id": cc.storage.conversation_id,
    });
    match record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &key,
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("ch-send:{item_id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "item_id": item_id, "status": status, "outbox_item": rec})
                .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error enqueueing channel message: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_channel_configure_thread(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(thread_key) = args
        .get("thread_key")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: channel_configure_thread requires `thread_key`".into(),
            is_error: true,
        };
    };
    let key = format!("thread_cfg:{owner}:{thread_key}");
    let existing = record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &key).ok();
    let version = existing
        .as_ref()
        .and_then(|r| r.get("version"))
        .and_then(Value::as_u64);
    let mut doc = existing
        .as_ref()
        .and_then(|r| r.get("value"))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"thread_key": thread_key}));
    for k in ["mode", "project_path", "auto_reply"] {
        if let Some(v) = args.get(k).filter(|v| !v.is_null()) {
            doc[k] = v.clone();
        }
    }
    doc["updated_at"] = json!(now_iso());
    match record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &key,
        doc.clone(),
        version,
        &cc.storage.cmd_id(&format!("ch-cfg:{thread_key}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "thread_config": doc}).to_string(),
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
    let owner = cc.storage.owner_user_id;
    let Some(thread_key) = args
        .get("thread_key")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: thread_key is required".into(),
            is_error: true,
        };
    };
    let key = format!("sub:{owner}:{thread_key}");
    let existing = record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &key).ok();
    let version = existing
        .as_ref()
        .and_then(|r| r.get("version"))
        .and_then(Value::as_u64);
    let doc = json!({
        "thread_key": thread_key,
        "subscribed": subscribe,
        "project_path": args.get("project_path").cloned().unwrap_or(Value::Null),
        "updated_at": now_iso(),
    });
    match record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &key,
        doc.clone(),
        version,
        &cc.storage
            .cmd_id(&format!("ch-sub:{subscribe}:{thread_key}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "subscription": doc}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error updating channel subscription: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_channel_outbox(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let status_filter = args.get("status").and_then(Value::as_str);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100) as usize;
    let rows = match record_list(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&format!("outbox:{owner}:")),
        200,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading channel outbox: {err}"),
                is_error: true,
            }
        }
    };
    let items: Vec<Value> = rows
        .into_iter()
        .filter_map(|r| r.get("value").cloned())
        .filter(|v| status_filter.is_none_or(|st| v["status"].as_str() == Some(st)))
        .take(limit)
        .collect();
    ToolRun::Finished {
        output: json!({"count": items.len(), "items": items}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_channel_outbox_approve(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(item_id) = args
        .get("item_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: channel_outbox_approve requires `item_id`".into(),
            is_error: true,
        };
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("approve");
    let key = format!("outbox:{owner}:{}", item_id.trim());
    let row = match record_get(cc.storage.client, owner, CHANNELS_NAMESPACE, &key) {
        Ok(r) if r.get("value").is_some_and(Value::is_object) => r,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({"error": "outbox_item_not_found", "item_id": item_id}).to_string(),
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
    let next_status = if action == "cancel" {
        "cancelled"
    } else {
        "pending"
    };
    let mut doc = row["value"].clone();
    doc["status"] = json!(next_status);
    doc["approved_at"] = json!(now_iso());
    match record_put(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        &key,
        doc.clone(),
        row.get("version").and_then(Value::as_u64),
        &cc.storage.cmd_id(&format!("ch-outbox-{action}:{item_id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "item": doc}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error updating outbox item: {err}"),
            is_error: true,
        },
    }
}

// ── Watchdog tools ───────────────────────────────────────────────────────────

pub(super) fn tool_watchdog_snapshot(cc: &CoordinationContext<'_>) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let bindings = record_list(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
        200,
    )
    .unwrap_or_default();
    let workers = record_list(
        cc.storage.client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        None,
        200,
    )
    .unwrap_or_default();
    let signals = record_list(
        cc.storage.client,
        owner,
        WATCHDOG_SIGNALS_NAMESPACE,
        None,
        100,
    )
    .unwrap_or_default();
    let dag_heads =
        record_list(cc.storage.client, owner, "project.dispatch.v1", None, 100).unwrap_or_default();
    let active_jobs = cc
        .storage
        .client
        .query(
            "worker_job.active.list",
            json!({"user_id": owner}).as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let open_signals: Vec<Value> = signals
        .into_iter()
        .filter_map(|r| r.get("value").cloned())
        .filter(|s| s["status"].as_str() != Some("resolved"))
        .collect();
    let active_workers: Vec<Value> = workers
        .iter()
        .filter_map(|r| r.get("value").cloned())
        .filter(|w| matches!(w["status"].as_str(), Some("running" | "pending")))
        .collect();
    let leads: Vec<Value> = bindings
        .into_iter()
        .filter_map(|r| {
            let v = r.get("value")?;
            let conv_id = v["conversationId"].as_str()?;
            let proj = v["projectPath"].as_str()?;
            let running = active_jobs
                .iter()
                .any(|j| j["conversationId"].as_str() == Some(conv_id));
            let pending_workers = workers
                .iter()
                .filter(|w| {
                    w["value"]["parent_conversation_id"].as_str() == Some(conv_id)
                        && matches!(w["value"]["status"].as_str(), Some("completed" | "failed"))
                        && w["value"]["review_status"].is_null()
                })
                .count();
            Some(json!({
                "project_path": proj,
                "conversation_id": conv_id,
                "running": running,
                "unreviewed_worker_results": pending_workers,
                "stalled": !running && pending_workers > 0,
            }))
        })
        .collect();

    let dag_nodes: Vec<Value> = dag_heads
        .into_iter()
        .filter_map(|r| r.get("value").cloned())
        .flat_map(|v| {
            let proj = v
                .get("projectPath")
                .or_else(|| v.get("project_path"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            v.get("nodes")
                .or_else(|| v.get("task_nodes"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(move |mut node| {
                    if let Some(obj) = node.as_object_mut() {
                        obj.entry("project_path".to_owned())
                            .or_insert_with(|| Value::String(proj.clone()));
                    }
                    node
                })
        })
        .collect();

    ToolRun::Finished {
        output: json!({
            "captured_at": now_iso(),
            "leads": leads,
            "active_workers": active_workers,
            "dag_task_nodes": dag_nodes,
            "active_jobs_count": active_jobs.len(),
            "open_signals": open_signals,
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
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let resolution = args
        .get("resolution")
        .and_then(Value::as_str)
        .unwrap_or("resolved");
    let mut resolved = Vec::new();
    for id in ids {
        if let Ok(row) = record_get(cc.storage.client, owner, WATCHDOG_SIGNALS_NAMESPACE, &id) {
            if row.get("value").is_some_and(Value::is_object) {
                let mut doc = row["value"].clone();
                doc["status"] = json!("resolved");
                doc["resolution"] = json!(resolution);
                doc["resolved_at"] = json!(now_iso());
                if record_put(
                    cc.storage.client,
                    owner,
                    WATCHDOG_SIGNALS_NAMESPACE,
                    &id,
                    doc,
                    row.get("version").and_then(Value::as_u64),
                    &cc.storage.cmd_id(&format!("wd-resolve:{id}")),
                )
                .is_ok()
                {
                    resolved.push(id);
                }
            }
        }
    }
    ToolRun::Finished {
        output: json!({"ok": true, "resolved": resolved}).to_string(),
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
    let due_at_ms = now_unix_ms().saturating_add(delay_min * 60_000);
    let id = short_id("recheck", &format!("{owner}:{}:{reason}", now_unix_ms()));
    let rec = json!({
        "id": id,
        "delay_minutes": delay_min,
        "reason": reason,
        "scheduled_at": now_iso(),
        "due_at_ms": due_at_ms,
        "status": "scheduled",
    });
    // Wire a real one-shot `tofu-scheduler` wake task so the Watchdog actually
    // wakes up at `due_at_ms` rather than leaving a passive dead-letter record.
    let sched_payload = json!({
        "user_id": owner,
        "task_id": format!("wd-recheck-{id}"),
        "name": format!("Watchdog recheck: {reason}"),
        "task_type": "project_wake",
        "conversation_id": cc.storage.conversation_id,
        "prompt": format!("[Watchdog Scheduled Recheck]\nReason: {reason}\nRun watchdog_snapshot and verify recovery."),
        "schedule": format!("@once:{due_at_ms}"),
        "next_run_at_ms": due_at_ms,
        "max_executions": 1,
        "enabled": true,
    });
    let scheduler_armed = cc
        .storage
        .client
        .command(
            "scheduler.task.upsert",
            sched_payload.as_object(),
            Some(&cc.storage.cmd_id(&format!("wd-recheck-sched:{id}"))),
            None,
        )
        .is_ok();
    match record_put(
        cc.storage.client,
        owner,
        WATCHDOG_SIGNALS_NAMESPACE,
        &format!("recheck:{id}"),
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("wd-recheck:{id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "scheduler_armed": scheduler_armed,
                "recheck": rec
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error scheduling recheck: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_watchdog_message(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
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
    let id = short_id(
        "wdmsg",
        &format!("{}:{conv_id}:{}", cc.storage.owner_user_id, now_unix_ms()),
    );
    let rec = json!({
        "id": id,
        "conversation_id": conv_id.trim(),
        "kind": kind,
        "message": message,
        "created_at": now_iso(),
        "status": "pending",
    });
    match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WATCHDOG_SIGNALS_NAMESPACE,
        &format!("msg:{id}"),
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("wd-msg:{id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "queued": rec}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error recording watchdog message: {err}"),
            is_error: true,
        },
    }
}

// ── Live Watchdog Signal Producer & Turn-Boundary Message Drain ──────────────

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
    if owner == 0 || conversation_id.is_empty() {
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
    let rows = record_list(client, owner, WATCHDOG_SIGNALS_NAMESPACE, Some("msg:"), 64).ok()?;
    let mut delivered_lines = Vec::new();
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
        if !msg.is_empty() {
            delivered_lines.push(format!("- [{kind}] {msg}"));
        }
        if !id.is_empty() {
            let mut updated = val.clone();
            updated["status"] = json!("delivered");
            updated["delivered_at"] = json!(now_iso());
            let _ = record_put(
                client,
                owner,
                WATCHDOG_SIGNALS_NAMESPACE,
                &format!("msg:{id}"),
                updated,
                row.get("version").and_then(Value::as_u64),
                &format!("wd-msg-deliver:{id}:{}", now_unix_ms()),
            );
        }
    }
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
        cfg.insert(
            tofu_contracts::coordinator_report::ATTEMPT_SCOPE.into(),
            json!({
                "owner": owner,
                "projectPath": home,
                "coordinatorId": router_conv,
                "bindingRevision": rev,
            }),
        );
    }
    let text = format!("[Watchdog Notice · severity={severity}]\nSubject: {subject}\n\n{summary}");
    match enqueue_live_turn(
        cc.storage.client,
        owner,
        router_conv,
        &text,
        cfg,
        None,
        false,
        false,
        &cc.storage.cmd_id("wd-notify-router"),
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({"ok": true, "router_conversation_id": router_conv, "attempt_id": res["attempt"]["attemptId"]}).to_string(),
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
                "Error updating watchdog review schedule: [{}] {}",
                err.code, err.message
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
    let active_jobs = cc
        .storage
        .client
        .query(
            "worker_job.active.list",
            json!({"user_id": owner, "conversation_id": conv_id}).as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    if !active_jobs.is_empty() {
        return ToolRun::Finished {
            output: json!({"ok": false, "skipped": "already_running", "conversation_id": conv_id})
                .to_string(),
            is_error: false,
        };
    }
    let doc = read_conversation_doc(cc.storage.client, owner, &conv_id, false).ok();
    let proj = doc
        .as_ref()
        .and_then(|d| d.get("settings").or_else(|| d["metadata"].get("settings")))
        .and_then(|s| s.get("projectPath"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .unwrap_or_default();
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
    if !proj.is_empty() {
        cfg.insert("projectPath".into(), json!(proj));
        cfg.insert("workspace".into(), json!(proj));
        if let Ok(row) = record_get(
            cc.storage.client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &proj),
        ) {
            if let Some(rev) = row.get("version").and_then(Value::as_u64) {
                cfg.insert(
                    tofu_contracts::coordinator_report::ATTEMPT_SCOPE.into(),
                    json!({
                        "owner": owner,
                        "projectPath": proj,
                        "coordinatorId": conv_id,
                        "bindingRevision": rev,
                    }),
                );
            }
        }
    }
    let text = format!(
        "[Watchdog Stalled-Lead Resume]\nReason: {reason}\nInspect pending Workers (`get_project_workers`) and your task board (`update_task_progress`), review any completed Worker results, or dispatch ready work."
    );
    match enqueue_live_turn(
        cc.storage.client,
        owner,
        &conv_id,
        &text,
        cfg,
        None,
        false,
        false,
        &cc.storage.cmd_id(&format!("wd-resume:{conv_id}")),
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({"ok": true, "resumed_conversation_id": conv_id, "attempt_id": res["attempt"]["attemptId"]}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error resuming stalled lead {conv_id}: {err}"),
            is_error: true,
        },
    }
}
