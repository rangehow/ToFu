use serde_json::{json, Map, Value};

use crate::engine::tools::coordination_runtime::{
    append_owner_delegation_audit, binding_key, check_owner_standing_delegation,
    normalize_project_path, now_iso, now_unix_ms, read_conversation_doc, record_get,
    record_list_all, record_put, router_home_path, short_id, CoordinationContext,
    COORDINATION_BINDING_NAMESPACE,
};
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

use super::router_routing::*;
use super::*;

pub(in crate::engine::tools) fn tool_router_portfolio(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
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

pub(in crate::engine::tools) fn tool_router_instruction_create(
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

pub(in crate::engine::tools) fn tool_router_instruction_list(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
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

pub(in crate::engine::tools) fn tool_router_instruction_cancel(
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

pub(in crate::engine::tools) fn tool_owner_settings(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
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
