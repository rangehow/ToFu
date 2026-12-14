use serde_json::{json, Map, Value};

use crate::engine::tools::coordination_runtime::{
    binding_key, enqueue_or_steer_live_turn, normalize_project_path, record_get, record_list_all,
    resolve_conversation_model, router_home_path, sha256_hex, watchdog_home_path,
    CoordinationContext, COORDINATION_BINDING_NAMESPACE, QUESTIONS_NAMESPACE,
};
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

use super::router_projects::*;
use super::*;

pub(super) fn find_standing_instruction(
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

pub(super) fn find_proactive_question(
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

pub(in crate::engine::tools) fn tool_route_to_project(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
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
