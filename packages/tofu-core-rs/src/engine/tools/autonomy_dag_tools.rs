//! Storage-backed Autonomy (`emit_scoped_directive`, `revoke_scoped_directive`,
//! `evaluate_decision_proposal`, `resolve_decision_proposal`, `rework_decision_memo`)
//! and DAG (`admit_dag`, `verify_dag_node`, `topology_board`, `pd_dag_*`) tool handlers.
//!
//! Instead of requiring callers to pass raw serialized `"state"` blobs into a
//! stateless CLI helper, each tool loads live owner-scoped `project.dispatch`
//! records (`head`, `scoped_directives`, `dag_revisions`, `task_nodes`,
//! `decisions`, `decision_memos`), transitions them through the single
//! authoritative pure state machines (`tofu_channels_router::router::autonomy_rpc`
//! and `tofu_project::dag_rpc`), and commits atomically via `project.dispatch.commit`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use tofu_bytes_util::sha256_hex;
use tofu_channels_router::router::autonomy_rpc;
use tofu_project::dag_pump::TransitionEffects;
use tofu_project::dag_rpc;
use tofu_project::topology_tracker::{mark_worker_running, DagTaskNode, TaskNodeState};

use super::coordination_runtime::{
    binding_key, build_wake_execution_config, effective_project_path, normalize_project_path,
    now_unix_ms, project_dispatch_commit, project_dispatch_get, project_dispatch_list_page,
    project_dispatch_projects, read_conversation_doc, record_get, record_list,
    resolve_conversation_model, resolve_worker_model, router_home_path, watchdog_home_path,
    CoordinationContext, COORDINATION_BINDING_NAMESPACE,
};
use super::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

/// External storage page size contract for `project.dispatch.list`.
const DISPATCH_LIST_PAGE_ROWS: usize = 64;
use tofu_contracts::project_dispatch::HEAD_KEY_DAG_PUMP as DAG_STATE_KEY;
use tofu_contracts::project_dispatch::HEAD_KEY_PENDING_DISPATCH_EFFECTS as PENDING_EFFECTS_KEY;

fn dispatch_key_prefix(owner: u64, project_path: &str, collection: &str) -> String {
    format!(
        "{owner}:{}:{collection}:",
        sha256_hex(project_path.as_bytes())
    )
}

struct DispatchCollectionSnapshot {
    docs: BTreeMap<String, (u64, Value)>,
}

fn load_collection(
    cc: &CoordinationContext<'_>,
    project_path: &str,
    collection: &str,
) -> Result<DispatchCollectionSnapshot, String> {
    let owner = cc.storage.owner_user_id;
    let key_prefix = dispatch_key_prefix(owner, project_path, collection);
    let mut docs = BTreeMap::new();
    let mut after_key: Option<String> = None;
    loop {
        let rows = project_dispatch_list_page(
            cc.storage.client,
            owner,
            project_path,
            collection,
            None,
            after_key.as_deref(),
            DISPATCH_LIST_PAGE_ROWS,
        )?;
        if rows.is_empty() {
            break;
        }
        let page_len = rows.len();
        let mut last_key = String::new();
        for row in rows {
            let raw_key = row["key"].as_str().unwrap_or("");
            if !raw_key.is_empty() {
                last_key = raw_key.to_owned();
            }
            let id = raw_key
                .strip_prefix(&key_prefix)
                .or_else(|| raw_key.rsplit(':').next())
                .filter(|s| !s.is_empty());
            let Some(id) = id else {
                continue;
            };
            let doc = project_dispatch_get(cc.storage.client, owner, project_path, collection, id)?;
            if let Some(val) = doc.get("value").filter(|v| v.is_object()) {
                let ver = doc.get("version").and_then(Value::as_u64).unwrap_or(0);
                docs.insert(id.to_owned(), (ver, val.clone()));
            }
        }
        if page_len < DISPATCH_LIST_PAGE_ROWS
            || last_key.is_empty()
            || after_key.as_deref() == Some(last_key.as_str())
        {
            break;
        }
        after_key = Some(last_key);
    }
    Ok(DispatchCollectionSnapshot { docs })
}

fn load_head(
    cc: &CoordinationContext<'_>,
    project_path: &str,
) -> Result<(u64, Map<String, Value>), String> {
    let row = project_dispatch_get(
        cc.storage.client,
        cc.storage.owner_user_id,
        project_path,
        "head",
        "root",
    )?;
    let rev = row.get("version").and_then(Value::as_u64).unwrap_or(0);
    let state = row
        .pointer("/value/state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok((rev, state))
}

fn values_map(snap: &DispatchCollectionSnapshot) -> Value {
    let mut map = Map::new();
    for (id, (_, val)) in &snap.docs {
        map.insert(id.clone(), val.clone());
    }
    Value::Object(map)
}

fn diff_collection_changes(
    collection: &str,
    before: &DispatchCollectionSnapshot,
    after: &Value,
) -> Vec<Value> {
    let mut changes = Vec::new();
    if let Some(after_map) = after.as_object() {
        for (id, next_val) in after_map {
            let (expected_ver, unchanged) = match before.docs.get(id) {
                Some((ver, prev_val)) => (*ver, prev_val == next_val),
                None => (0, false),
            };
            if !unchanged {
                changes.push(json!({
                    "collection": collection,
                    "id": id,
                    "expected_version": expected_ver,
                    "value": next_val,
                }));
            }
        }
    }
    changes
}

fn find_project_holding_doc(
    cc: &CoordinationContext<'_>,
    explicit_project: Option<&str>,
    collection: &str,
    doc_id: &str,
) -> Result<Option<(String, u64, Value)>, String> {
    let owner = cc.storage.owner_user_id;
    if let Some(proj) = explicit_project.filter(|s| !s.is_empty()) {
        let norm = normalize_project_path(proj);
        let row = project_dispatch_get(cc.storage.client, owner, &norm, collection, doc_id)?;
        if let Some(val) = row.get("value").filter(|v| v.is_object()) {
            let ver = row.get("version").and_then(Value::as_u64).unwrap_or(0);
            return Ok(Some((norm, ver, val.clone())));
        }
        return Ok(None);
    }
    let heads = project_dispatch_projects(cc.storage.client, owner, 64)?;
    for head in heads {
        let Some(proj) = head["value"]["projectPath"]
            .as_str()
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Ok(row) = project_dispatch_get(cc.storage.client, owner, proj, collection, doc_id) {
            if let Some(val) = row.get("value").filter(|v| v.is_object()) {
                let ver = row.get("version").and_then(Value::as_u64).unwrap_or(0);
                return Ok(Some((proj.to_owned(), ver, val.clone())));
            }
        }
    }
    Ok(None)
}

fn require_l0(cc: &CoordinationContext<'_>, tool_name: &str) -> Result<(), ToolRun> {
    if cc.role != SessionRole::GlobalRouterL0 && cc.role != SessionRole::Unspecified {
        return Err(ToolRun::RefusedBeforeEntry {
            reason: format!(
                "{tool_name} requires GlobalRouterL0 (caller is {:?})",
                cc.role
            ),
        });
    }
    Ok(())
}

fn require_coordinator_or_router(
    cc: &CoordinationContext<'_>,
    tool_name: &str,
) -> Result<(), ToolRun> {
    if matches!(cc.role, SessionRole::TaskWorkerL2 | SessionRole::Watchdog) {
        return Err(ToolRun::RefusedBeforeEntry {
            reason: format!("{:?} is not permitted to call {tool_name}", cc.role),
        });
    }
    Ok(())
}

// ── Scoped Directive tools (L0-only) ─────────────────────────────────────────

pub(super) fn tool_emit_scoped_directive(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_l0(cc, "emit_scoped_directive") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(raw_target) = args
        .get("target_project_path")
        .or_else(|| args.get("project_path"))
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output:
                "Error: emit_scoped_directive requires `target_project_path` (or `project_path`)"
                    .into(),
            is_error: true,
        };
    };
    let target_project = normalize_project_path(raw_target);
    let Some(clean_objective) = args
        .get("clean_objective")
        .or_else(|| args.get("objective"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: emit_scoped_directive requires `clean_objective`".into(),
            is_error: true,
        };
    };

    let constraints = args
        .get("constraints")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let origin_kind = args
        .get("origin_kind")
        .cloned()
        .unwrap_or_else(|| json!({"kind": "global_router_triage"}));
    let source_turn_id = args
        .get("source_turn_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(cc.storage.call_id);

    // Load live bound project paths and reserved system paths.
    let mut bound_projects: Vec<String> = Vec::new();
    if let Ok(rows) = record_list(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
        200,
    ) {
        for row in rows {
            if let Some(p) = row["value"]["projectPath"]
                .as_str()
                .map(normalize_project_path)
                .filter(|s| !s.is_empty())
            {
                bound_projects.push(p);
            }
        }
    }
    let mut reserved_paths: Vec<String> = Vec::new();
    if let Some(root) = cc.data_root {
        reserved_paths.push(router_home_path(root, owner));
        reserved_paths.push(watchdog_home_path(root, owner));
    }
    let now_ms = now_unix_ms() as i64;
    let payload = json!({
        "owner_id": owner as i64,
        "source_router_conv_id": cc.storage.conversation_id,
        "source_turn_id": source_turn_id,
        "target_project_path": target_project,
        "clean_objective": clean_objective,
        "constraints": constraints,
        "origin_kind": origin_kind,
        "bound_project_paths": bound_projects,
        "reserved_system_paths": reserved_paths,
        "now_ms": now_ms,
    });
    let result = match autonomy_rpc::dispatch_directive("emit", &payload) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    };
    let directive = result["directive"].clone();
    let directive_id = directive["directiveId"]
        .as_str()
        .or_else(|| directive["directive_id"].as_str())
        .unwrap_or("");
    if directive_id.is_empty() {
        return ToolRun::Finished {
            output: "Error: emitted directive missing directiveId".into(),
            is_error: true,
        };
    }

    // Persist into `project.dispatch` (`scoped_directives` collection + head CAS).
    for attempt in 0..4u32 {
        let (head_rev, mut head_state) = match load_head(cc, &target_project) {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading project.dispatch head: {err}"),
                    is_error: true,
                };
            }
        };
        head_state.insert("lastDirectiveId".into(), json!(directive_id));
        head_state.insert("lastDirectiveAtMs".into(), json!(now_ms));
        let changes = vec![json!({
            "collection": "scoped_directives",
            "id": directive_id,
            "expected_version": 0,
            "value": directive,
        })];
        match project_dispatch_commit(
            cc.storage.client,
            owner,
            &target_project,
            Some(head_rev),
            Some(Value::Object(head_state)),
            changes,
            Some(
                &cc.storage
                    .cmd_id(&format!("emit-dir:{directive_id}:{attempt}")),
            ),
        ) {
            Ok(_) => {
                // Actually wake the target Project Coordinator so scoped
                // directives never sit dead in `project.dispatch/scoped_directives`.
                let mut coord_conv_id: Option<String> = None;
                let mut coordinator_woken = false;
                if let Ok(binding) = record_get(
                    cc.storage.client,
                    owner,
                    COORDINATION_BINDING_NAMESPACE,
                    &binding_key(owner, &target_project),
                ) {
                    if let Some(cid) = binding["value"]["conversationId"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != cc.storage.conversation_id)
                    {
                        coord_conv_id = Some(cid.to_owned());
                        let constraint_lines = directive
                            .get("constraints")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(|c| format!("- {c}"))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();
                        let mut wake_text = format!(
                            "[Scoped Directive {directive_id}]\nProject: {target_project}\nObjective: {clean_objective}"
                        );
                        if !constraint_lines.is_empty() {
                            wake_text.push_str(&format!("\nConstraints:\n{constraint_lines}"));
                        }
                        wake_text.push_str(
                            "\n\nReview this scoped directive from Global Router, update your task board or DAG (`admit_dag` / `update_task_progress`), and dispatch work immediately.",
                        );
                        let model = resolve_conversation_model(
                            cc.storage.client,
                            owner,
                            cid,
                            Some(cc.storage.conversation_id),
                            cc.data_root,
                        )
                        .unwrap_or_else(|| "default".to_owned());
                        let conv_doc =
                            read_conversation_doc(cc.storage.client, owner, cid, false).ok();
                        let cfg = build_wake_execution_config(
                            cc.storage.client,
                            owner,
                            &model,
                            "project_coordinator_l1",
                            &target_project,
                            conv_doc.as_ref(),
                            cc.data_root,
                        );
                        let wake_cmd = format!("scoped-directive:{directive_id}");
                        let now_ms = now_unix_ms() as i64;
                        let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
                            owner_user_id: owner as i64,
                            target_conv_id: cid.to_owned(),
                            semantic_key: format!("scoped_directive:{directive_id}"),
                            kind: tofu_contracts::lead_inbox::LeadInboxKind::ScopedDirective,
                            priority: tofu_contracts::lead_inbox::LeadInboxKind::ScopedDirective
                                .default_priority(),
                            source_conv_id: Some(cc.storage.conversation_id.to_owned()),
                            subject_id: directive_id.to_owned(),
                            title: format!("Scoped directive for {target_project}"),
                            summary: wake_text.clone(),
                            payload: json!({
                                "directiveId": directive_id,
                                "projectPath": target_project,
                                "objective": clean_objective,
                            }),
                            coalesced_count: 1,
                            first_seen_ms: now_ms,
                            last_seen_ms: now_ms,
                            state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
                            consumed_by_turn_id: None,
                            consumed_at_ms: None,
                        };
                        if super::lead_inbox::deliver_or_coalesce_lead_wake(
                            cc.storage.client,
                            owner,
                            cid,
                            inbox_item,
                            &format!("Scoped directive {directive_id} for {target_project}"),
                            &wake_text,
                            cfg,
                            &wake_cmd,
                        )
                        .is_ok()
                        {
                            coordinator_woken = true;
                        }
                    }
                }
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "project_path": target_project,
                        "directive_id": directive_id,
                        "directive": directive,
                        "receipt": result["receipt"],
                        "coordinator_conversation_id": coord_conv_id,
                        "coordinator_woken": coordinator_woken,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
            Err(err) if err.contains("database_conflict") && attempt < 3 => continue,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error committing scoped directive: {err}"),
                    is_error: true,
                };
            }
        }
    }
    ToolRun::Finished {
        output: "Error: emit_scoped_directive CAS did not converge".into(),
        is_error: true,
    }
}

pub(super) fn tool_revoke_scoped_directive(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_l0(cc, "revoke_scoped_directive") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(directive_id) = args
        .get("directive_id")
        .or_else(|| args.get("directiveId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: revoke_scoped_directive requires `directive_id`".into(),
            is_error: true,
        };
    };
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("owner_revoked");
    let explicit_project = args
        .get("project_path")
        .or_else(|| args.get("target_project_path"))
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (project_path, doc_ver, directive_doc) =
        match find_project_holding_doc(cc, explicit_project, "scoped_directives", directive_id) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "directive_not_found",
                        "directive_id": directive_id,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading scoped directive: {err}"),
                    is_error: true,
                };
            }
        };

    let now_ms = now_unix_ms() as i64;
    let result = match autonomy_rpc::dispatch_directive(
        "revoke",
        &json!({
            "directive": directive_doc,
            "reason": reason,
            "now_ms": now_ms,
        }),
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    };
    let updated_directive = result["directive"].clone();

    let changes = vec![json!({
        "collection": "scoped_directives",
        "id": directive_id,
        "expected_version": doc_ver,
        "value": updated_directive,
    })];
    match project_dispatch_commit(
        cc.storage.client,
        owner,
        &project_path,
        None,
        None,
        changes,
        Some(&cc.storage.cmd_id(&format!("revoke-dir:{directive_id}"))),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "project_path": project_path,
                "directive_id": directive_id,
                "directive": updated_directive,
                "receipt": result["receipt"],
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error committing revoked directive: {err}"),
            is_error: true,
        },
    }
}

// ── Three-Tier Decision Gate & Memo Rework tools ─────────────────────────────

pub(super) fn tool_evaluate_decision_proposal(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_coordinator_or_router(cc, "evaluate_decision_proposal") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let caller_role = match cc.role {
        SessionRole::GlobalRouterL0 => "global_router_l0",
        SessionRole::AttendedCoordinator | SessionRole::ProjectCoordinatorL1 => {
            "project_coordinator_l1"
        }
        SessionRole::Unspecified => "project_coordinator_l1",
        SessionRole::TaskWorkerL2 | SessionRole::Watchdog => "task_worker_l2",
    };

    // Accept either `args.proposal` (object) or flat top-level fields.
    let mut proposal = match args.get("proposal").and_then(Value::as_object) {
        Some(obj) => obj.clone(),
        None => args.as_object().cloned().unwrap_or_default(),
    };
    let project_path = proposal
        .get("project_path")
        .or_else(|| args.get("project_path"))
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| effective_project_path(cc, args));
    proposal.insert("project_path".into(), json!(project_path));

    for attempt in 0..4u32 {
        let (head_rev, head_state) = match load_head(cc, &project_path) {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error loading project.dispatch head: {err}"),
                    is_error: true,
                };
            }
        };
        let decisions_snap = match load_collection(cc, &project_path, "decisions") {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error loading decisions: {err}"),
                    is_error: true,
                };
            }
        };
        let memos_snap = match load_collection(cc, &project_path, "decision_memos") {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error loading decision_memos: {err}"),
                    is_error: true,
                };
            }
        };
        let dag_revision = head_dag_revision(&head_state).max(1);

        // Fill in live defaults for coordinator_conv_id, dag_revision, and context_sha256
        // when the LLM omits boilerplate context fields.
        let tier = proposal
            .get("tier")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if tier == "tier2_optimistic_default" && !proposal.contains_key("dag_revision") {
            proposal.insert("dag_revision".into(), json!(dag_revision));
        }
        if tier == "tier3_redline" {
            proposal
                .entry("coordinator_conv_id".to_owned())
                .or_insert_with(|| json!(cc.storage.conversation_id));
            proposal
                .entry("expected_dag_revision".to_owned())
                .or_insert_with(|| json!(dag_revision));
            if !proposal.contains_key("context_sha256") {
                let nodes_snap = load_collection(cc, &project_path, "task_nodes").unwrap_or(
                    DispatchCollectionSnapshot {
                        docs: BTreeMap::new(),
                    },
                );
                let (pump_slots, _) = resolve_dag_slots(&Value::Null, &head_state);
                let ctx_sha = dag_rpc::board_snapshot(&json!({
                    "dag_revision": dag_revision,
                    "nodes": values_map(&nodes_snap),
                    "max_parallel_slots": pump_slots,
                }))
                .ok()
                .and_then(|b| b["contextSha256"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "0".repeat(64));
                proposal.insert("context_sha256".into(), json!(ctx_sha));
            }
        }

        let now_ms = now_unix_ms() as i64;
        let evaluated = match autonomy_rpc::dispatch_decision(
            "evaluate",
            &json!({
                "owner_id": owner as i64,
                "caller_role": caller_role,
                "proposal": Value::Object(proposal.clone()),
                "decisions": values_map(&decisions_snap),
                "memos": values_map(&memos_snap),
                "now_ms": now_ms,
            }),
        ) {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: json!({"ok": false, "error": err.code(), "detail": err.message})
                        .to_string(),
                    is_error: true,
                };
            }
        };

        let mut changes =
            diff_collection_changes("decisions", &decisions_snap, &evaluated["decisions"]);
        changes.extend(diff_collection_changes(
            "decision_memos",
            &memos_snap,
            &evaluated["memos"],
        ));

        if changes.is_empty() {
            return ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "project_path": project_path,
                    "outcome": evaluated["outcome"],
                })
                .to_string(),
                is_error: false,
            };
        }

        let mut next_head = head_state.clone();
        next_head.insert("lastDecisionAtMs".into(), json!(now_ms));
        match project_dispatch_commit(
            cc.storage.client,
            owner,
            &project_path,
            Some(head_rev),
            Some(Value::Object(next_head)),
            changes,
            Some(&cc.storage.cmd_id(&format!("eval-dec:{attempt}"))),
        ) {
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "project_path": project_path,
                        "outcome": evaluated["outcome"],
                    })
                    .to_string(),
                    is_error: false,
                };
            }
            Err(err) if err.contains("database_conflict") && attempt < 3 => continue,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error committing evaluated decision: {err}"),
                    is_error: true,
                };
            }
        }
    }
    ToolRun::Finished {
        output: "Error: evaluate_decision_proposal CAS did not converge".into(),
        is_error: true,
    }
}

pub(super) fn tool_resolve_decision_proposal(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_l0(cc, "resolve_decision_proposal") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(decision_id) = args
        .get("decision_id")
        .or_else(|| args.get("decisionId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: resolve_decision_proposal requires `decision_id`".into(),
            is_error: true,
        };
    };
    let Some(chosen_option_id) = args
        .get("chosen_option_id")
        .or_else(|| args.get("chosenOptionId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: resolve_decision_proposal requires `chosen_option_id`".into(),
            is_error: true,
        };
    };
    let explicit_project = args
        .get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (project_path, doc_ver, decision_doc) =
        match find_project_holding_doc(cc, explicit_project, "decisions", decision_id) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "decision_not_found",
                        "decision_id": decision_id,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading decision {decision_id}: {err}"),
                    is_error: true,
                };
            }
        };

    let now_ms = now_unix_ms() as i64;
    let resolved = match autonomy_rpc::dispatch_decision(
        "resolve",
        &json!({
            "decisions": { decision_id: decision_doc },
            "decision_id": decision_id,
            "chosen_option_id": chosen_option_id,
            "now_ms": now_ms,
        }),
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    };
    let updated_decision = resolved["decision"].clone();
    let changes = vec![json!({
        "collection": "decisions",
        "id": decision_id,
        "expected_version": doc_ver,
        "value": updated_decision,
    })];
    match project_dispatch_commit(
        cc.storage.client,
        owner,
        &project_path,
        None,
        None,
        changes,
        Some(&cc.storage.cmd_id(&format!("resolve-dec:{decision_id}"))),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "project_path": project_path,
                "decision_id": decision_id,
                "decision": updated_decision,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error committing resolved decision: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_rework_decision_memo(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_l0(cc, "rework_decision_memo") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(memo_id) = args
        .get("memo_id")
        .or_else(|| args.get("memoId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: rework_decision_memo requires `memo_id`".into(),
            is_error: true,
        };
    };
    let Some(chosen_option_id) = args
        .get("chosen_option_id")
        .or_else(|| args.get("chosenOptionId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: rework_decision_memo requires `chosen_option_id`".into(),
            is_error: true,
        };
    };
    let explicit_project = args
        .get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (project_path, memo_ver, memo_doc) =
        match find_project_holding_doc(cc, explicit_project, "decision_memos", memo_id) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "memo_not_found",
                        "memo_id": memo_id,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading decision memo {memo_id}: {err}"),
                    is_error: true,
                };
            }
        };

    let now_ms = now_unix_ms() as i64;
    let reworked = match autonomy_rpc::dispatch_memo(
        "rework",
        &json!({
            "memos": { memo_id: memo_doc },
            "memo_id": memo_id,
            "chosen_option_id": chosen_option_id,
            "source_router_conv_id": cc.storage.conversation_id,
            "now_ms": now_ms,
        }),
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": err.code(), "detail": err.message})
                    .to_string(),
                is_error: true,
            };
        }
    };

    let updated_memo = reworked["memos"][memo_id].clone();
    let directive = reworked["directive"].clone();
    let directive_id = directive["directiveId"]
        .as_str()
        .or_else(|| directive["directive_id"].as_str())
        .unwrap_or("");

    for attempt in 0..4u32 {
        let (head_rev, mut head_state) = match load_head(cc, &project_path) {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading project.dispatch head: {err}"),
                    is_error: true,
                };
            }
        };
        let mut changes = vec![json!({
            "collection": "decision_memos",
            "id": memo_id,
            "expected_version": memo_ver,
            "value": updated_memo,
        })];
        if !directive_id.is_empty() {
            head_state.insert("lastDirectiveId".into(), json!(directive_id));
            changes.push(json!({
                "collection": "scoped_directives",
                "id": directive_id,
                "expected_version": 0,
                "value": directive,
            }));
        }
        match project_dispatch_commit(
            cc.storage.client,
            owner,
            &project_path,
            Some(head_rev),
            Some(Value::Object(head_state)),
            changes,
            Some(
                &cc.storage
                    .cmd_id(&format!("rework-memo:{memo_id}:{attempt}")),
            ),
        ) {
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "project_path": project_path,
                        "memo_id": memo_id,
                        "memo": updated_memo,
                        "directive": directive,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
            Err(err) if err.contains("database_conflict") && attempt < 3 => continue,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error committing memo rework: {err}"),
                    is_error: true,
                };
            }
        }
    }
    ToolRun::Finished {
        output: "Error: rework_decision_memo CAS did not converge".into(),
        is_error: true,
    }
}

// ── Static DAG tools (`admit_dag`, `verify_dag_node`, `topology_board`, `pd_dag_*`) ──

fn head_dag_revision(head_state: &Map<String, Value>) -> u64 {
    head_state
        .get(DAG_STATE_KEY)
        .and_then(|d| d.get("dagRevision"))
        .and_then(Value::as_u64)
        .or_else(|| head_state.get("dagRevision").and_then(Value::as_u64))
        .unwrap_or(0)
}

fn head_dag_active_node_ids(head_state: &Map<String, Value>) -> BTreeSet<String> {
    head_state
        .get(DAG_STATE_KEY)
        .and_then(|d| d.get("nodeIds"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve the runtime pump slot limit: `0` or omitted means unlimited
/// (`usize::MAX`, per standing Principle 3: hardware never limits work).
fn resolve_dag_slots(args: &Value, head_state: &Map<String, Value>) -> (usize, usize) {
    let explicit = args
        .get("max_parallel_slots")
        .or_else(|| args.get("maxParallelSlots"))
        .and_then(Value::as_u64)
        .or_else(|| {
            head_state
                .get(DAG_STATE_KEY)
                .and_then(|d| d.get("maxParallelSlots"))
                .and_then(Value::as_u64)
        })
        .or_else(|| head_state.get("maxParallelSlots").and_then(Value::as_u64));
    match explicit {
        Some(n) if n > 0 => (n as usize, n as usize),
        _ => (usize::MAX, 0),
    }
}

/// Mirror `project_dispatch_service/runtime.rs`:
/// 1. Bind every `spawn_commands` entry by transitioning `Admitting -> Running`
///    with canonical `worker_conv_id = format!("dag-{owner}-{attempt}")` so
///    `replay_effects` will spawn it rather than discarding an unbound intent.
/// 2. Persist non-empty `TransitionEffects` into the `dispatch_effects` collection
///    and register the effect ID on `head_state["pendingDispatchEffects"]` so the
///    resident `project_dispatch_service` sweeper executes spawns, aborts, and
///    coordinator wakes durably and idempotently.
fn bind_and_persist_dag_effects(
    cc: &CoordinationContext<'_>,
    project_path: &str,
    head_state: &mut Map<String, Value>,
    nodes_val: &mut Value,
    effects_val: &Value,
    changes: &mut Vec<Value>,
) -> Result<Option<String>, String> {
    let owner = cc.storage.owner_user_id;
    let Ok(effects) = serde_json::from_value::<TransitionEffects>(effects_val.clone()) else {
        return Ok(None);
    };

    if !effects.spawn_commands.is_empty() {
        let mut nodes_map: BTreeMap<String, DagTaskNode> =
            serde_json::from_value(nodes_val.clone())
                .map_err(|e| format!("deserialize compiled DAG nodes for worker binding: {e}"))?;
        for spawn in &effects.spawn_commands {
            let Some(node) = nodes_map.get(&spawn.node_id) else {
                continue;
            };
            let TaskNodeState::Admitting { admitted_at_ms, .. } = node.state else {
                continue;
            };
            let attempt = spawn
                .spawn_idempotency_key
                .strip_prefix("spw:")
                .unwrap_or(&spawn.spawn_idempotency_key);
            mark_worker_running(
                &mut nodes_map,
                &spawn.node_id,
                format!("dag-{owner}-{attempt}"),
                attempt.to_owned(),
                admitted_at_ms,
            )
            .map_err(|e| format!("bind DAG worker attempt for {}: {e}", spawn.node_id))?;
        }
        *nodes_val = serde_json::to_value(&nodes_map)
            .map_err(|e| format!("serialize bound DAG nodes: {e}"))?;
    }

    if effects.spawn_commands.is_empty()
        && effects.abort_commands.is_empty()
        && effects.coordinator_wake.is_none()
    {
        return Ok(None);
    }
    let body =
        serde_json::to_value(&effects).map_err(|e| format!("serialize dispatch effects: {e}"))?;
    let effect_id = format!("effects:{}", sha256_hex(body.to_string().as_bytes()));
    let mut pending: Vec<String> = head_state
        .get(PENDING_EFFECTS_KEY)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let already_exists = pending.contains(&effect_id)
        || project_dispatch_get(
            cc.storage.client,
            owner,
            project_path,
            "dispatch_effects",
            &effect_id,
        )
        .ok()
        .is_some_and(|row| !row.is_null());
    if !already_exists {
        changes.push(json!({
            "collection": "dispatch_effects",
            "id": effect_id,
            "expected_version": 0,
            "value": body,
        }));
        pending.push(effect_id.clone());
        head_state.insert(PENDING_EFFECTS_KEY.into(), json!(pending));
    }
    Ok(Some(effect_id))
}

fn stamp_dag_pump_head(
    head_state: &mut Map<String, Value>,
    dag_revision: u64,
    stored_slots: usize,
    node_ids: Vec<String>,
    now_ms: i64,
) {
    let mut sorted_ids = node_ids;
    sorted_ids.sort();
    sorted_ids.dedup();
    head_state.insert(
        DAG_STATE_KEY.into(),
        json!({
            "dagRevision": dag_revision,
            "maxParallelSlots": stored_slots,
            "nodeIds": sorted_ids,
            "updatedAtMs": now_ms,
            "needsSweep": true,
        }),
    );
    // Keep legacy top-level keys synced for backwards compatibility.
    head_state.insert("dagRevision".into(), json!(dag_revision));
    head_state.insert("maxParallelSlots".into(), json!(stored_slots));
    head_state.insert("dagUpdatedAtMs".into(), json!(now_ms));
}

pub(super) fn tool_admit_dag(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_coordinator_or_router(cc, "admit_dag") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let project_path = effective_project_path(cc, args);
    let Some(raw_specs) = args
        .get("specs")
        .or_else(|| args.get("nodes"))
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
    else {
        return ToolRun::Finished {
            output:
                "Error: admit_dag requires a non-empty `specs` array of DAG node specifications"
                    .into(),
            is_error: true,
        };
    };

    // Auto-fill missing per-node `model` with the owner's configured Worker model
    // so live `NativeDispatchEffects::spawn_worker` always receives a frozen model.
    let default_worker_model = resolve_worker_model(
        cc.storage.client,
        owner,
        cc.storage.conversation_id,
        "implementer",
        "standard",
        cc.data_root,
    )
    .unwrap_or_else(|| "default".to_owned());
    let specs: Value = Value::Array(
        raw_specs
            .iter()
            .map(|spec| {
                let mut cloned = spec.clone();
                if let Some(obj) = cloned.as_object_mut() {
                    let missing_model = obj
                        .get("model")
                        .and_then(Value::as_str)
                        .is_none_or(|m| m.trim().is_empty());
                    if missing_model {
                        obj.insert("model".into(), json!(default_worker_model));
                    }
                }
                cloned
            })
            .collect(),
    );
    let source_directive_id = args
        .get("source_directive_id")
        .or_else(|| args.get("sourceDirectiveId"))
        .and_then(Value::as_str);

    for attempt in 0..4u32 {
        let (head_rev, mut head_state) = match load_head(cc, &project_path) {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading project.dispatch head: {err}"),
                    is_error: true,
                };
            }
        };
        let nodes_snap = match load_collection(cc, &project_path, "task_nodes") {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error loading existing DAG task_nodes: {err}"),
                    is_error: true,
                };
            }
        };
        let (pump_slots, stored_slots) = resolve_dag_slots(args, &head_state);
        let current_dag_rev = head_dag_revision(&head_state);
        let next_dag_rev = args
            .get("dag_revision")
            .and_then(Value::as_u64)
            .filter(|r| *r > current_dag_rev)
            .unwrap_or(current_dag_rev + 1);
        let now_ms = now_unix_ms() as i64;

        let mut payload = json!({
            "project_path": project_path,
            "dag_revision": next_dag_rev,
            "max_parallel_slots": pump_slots,
            "now_ms": now_ms,
            "specs": specs,
        });
        if let Some(dir_id) = source_directive_id {
            payload["source_directive_id"] = json!(dir_id);
        }
        let active_ids = head_dag_active_node_ids(&head_state);
        if !nodes_snap.docs.is_empty() {
            let mut prev = Map::new();
            for (id, (_, val)) in &nodes_snap.docs {
                if active_ids.is_empty() || active_ids.contains(id) {
                    prev.insert(id.clone(), val.clone());
                }
            }
            if !prev.is_empty() {
                payload["previous_nodes"] = Value::Object(prev);
            }
        }

        let mut compiled = match dag_rpc::compile_and_pump(&payload) {
            Ok(v) => v,
            Err(err) => {
                let map = err.to_response_map();
                return ToolRun::Finished {
                    output: json!({"ok": false, "error": map.get("error_type").unwrap_or(&json!("project_error")), "detail": map.get("error").unwrap_or(&json!(format!("{err:?}")))})
                        .to_string(),
                    is_error: true,
                };
            }
        };

        let mut nodes_val = compiled["nodes"].take();
        let effects_val = compiled["effects"].clone();
        let mut extra_changes = Vec::new();
        let persisted_effect_id = match bind_and_persist_dag_effects(
            cc,
            &project_path,
            &mut head_state,
            &mut nodes_val,
            &effects_val,
            &mut extra_changes,
        ) {
            Ok(id) => id,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error preparing DAG dispatch effects: {err}"),
                    is_error: true,
                };
            }
        };

        let mut changes = diff_collection_changes("task_nodes", &nodes_snap, &nodes_val);
        changes.extend(extra_changes);
        let node_ids: Vec<String> = nodes_val
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let rev_id = format!("rev:{next_dag_rev:08}");
        changes.push(json!({
            "collection": "dag_revisions",
            "id": rev_id,
            "expected_version": 0,
            "value": {
                "dagRevision": next_dag_rev,
                "sourceDirectiveId": source_directive_id,
                "maxParallelSlots": stored_slots,
                "admittedAtMs": now_ms,
                "nodeCount": node_ids.len(),
            },
        }));
        head_state.remove("dispatchDeliveredWakes");
        stamp_dag_pump_head(
            &mut head_state,
            next_dag_rev,
            stored_slots,
            node_ids,
            now_ms,
        );

        match project_dispatch_commit(
            cc.storage.client,
            owner,
            &project_path,
            Some(head_rev),
            Some(Value::Object(head_state)),
            changes,
            Some(
                &cc.storage
                    .cmd_id(&format!("admit-dag:{next_dag_rev}:{attempt}")),
            ),
        ) {
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "project_path": project_path,
                        "dag_revision": next_dag_rev,
                        "max_parallel_slots": stored_slots,
                        "pending_effect_id": persisted_effect_id,
                        "nodes": nodes_val,
                        "effects": effects_val,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
            Err(err) if err.contains("database_conflict") && attempt < 3 => continue,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error committing admitted DAG: {err}"),
                    is_error: true,
                };
            }
        }
    }
    ToolRun::Finished {
        output: "Error: admit_dag CAS did not converge".into(),
        is_error: true,
    }
}

pub(super) fn tool_verify_dag_node(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_coordinator_or_router(cc, "verify_dag_node") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let project_path = effective_project_path(cc, args);
    let Some(node_id) = args
        .get("node_id")
        .or_else(|| args.get("nodeId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: verify_dag_node requires `node_id`".into(),
            is_error: true,
        };
    };
    let Some(ok) = args
        .get("ok")
        .or_else(|| args.get("passed"))
        .and_then(Value::as_bool)
    else {
        return ToolRun::Finished {
            output: "Error: verify_dag_node requires boolean `ok` (or `passed`)".into(),
            is_error: true,
        };
    };

    for attempt in 0..4u32 {
        let (head_rev, mut head_state) = match load_head(cc, &project_path) {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading project.dispatch head: {err}"),
                    is_error: true,
                };
            }
        };
        let nodes_snap = match load_collection(cc, &project_path, "task_nodes") {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error loading DAG task_nodes: {err}"),
                    is_error: true,
                };
            }
        };
        let Some((_, existing_node)) = nodes_snap.docs.get(node_id) else {
            return ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "node_not_found",
                    "node_id": node_id,
                    "project_path": project_path,
                })
                .to_string(),
                is_error: true,
            };
        };
        let dag_revision = head_dag_revision(&head_state).max(1);
        let (pump_slots, stored_slots) = resolve_dag_slots(args, &head_state);
        let now_ms = now_unix_ms() as i64;
        let mut nodes_val = values_map(&nodes_snap);

        // If the node is still in `running`, promote it through `on_code_complete`
        // so the verifier verdict lands cleanly without requiring an extra plumbing call.
        let cur_status = existing_node
            .pointer("/state/status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if cur_status == "running" {
            let mut cc_payload = json!({
                "nodes": nodes_val,
                "node_id": node_id,
                "now_ms": now_ms,
            });
            if let Some(sha) = args
                .get("checkpoint_sha")
                .or_else(|| args.get("landed_sha"))
                .and_then(Value::as_str)
            {
                cc_payload["checkpoint_sha"] = json!(sha);
            }
            if let Ok(promoted) = dag_rpc::on_code_complete(&cc_payload) {
                nodes_val = promoted["nodes"].clone();
            }
        }

        let worker_conv_id = args
            .get("worker_conv_id")
            .or_else(|| args.get("worker_conversation_id"))
            .and_then(Value::as_str)
            .or_else(|| {
                existing_node
                    .pointer("/state/worker_conv_id")
                    .or_else(|| existing_node.pointer("/state/workerConvId"))
                    .and_then(Value::as_str)
            })
            .unwrap_or(cc.storage.conversation_id);

        let mut verify_payload = json!({
            "project_path": project_path,
            "dag_revision": dag_revision,
            "max_parallel_slots": pump_slots,
            "now_ms": now_ms,
            "node_id": node_id,
            "ok": ok,
            "nodes": nodes_val,
            "worker_conv_id": worker_conv_id,
        });
        if let Some(sha) = args.get("landed_sha").and_then(Value::as_str) {
            verify_payload["landed_sha"] = json!(sha);
        }
        if !ok {
            verify_payload["error_code"] = json!(args
                .get("error_code")
                .and_then(Value::as_str)
                .unwrap_or("VERIFICATION_FAILED"));
            verify_payload["error_summary"] = json!(args
                .get("error_summary")
                .or_else(|| args.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("Verification failed"));
        }

        let mut verified = match dag_rpc::on_verified(&verify_payload) {
            Ok(v) => v,
            Err(err) => {
                let map = err.to_response_map();
                return ToolRun::Finished {
                    output: json!({"ok": false, "error": map.get("error_type").unwrap_or(&json!("project_error")), "detail": map.get("error").unwrap_or(&json!(format!("{err:?}")))})
                        .to_string(),
                    is_error: true,
                };
            }
        };

        let mut next_nodes_val = verified["nodes"].take();
        let effects_val = verified["effects"].clone();
        let mut extra_changes = Vec::new();
        let persisted_effect_id = match bind_and_persist_dag_effects(
            cc,
            &project_path,
            &mut head_state,
            &mut next_nodes_val,
            &effects_val,
            &mut extra_changes,
        ) {
            Ok(id) => id,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error preparing DAG verification effects: {err}"),
                    is_error: true,
                };
            }
        };

        let mut changes = diff_collection_changes("task_nodes", &nodes_snap, &next_nodes_val);
        changes.extend(extra_changes);
        let active_ids: Vec<String> = {
            let existing = head_dag_active_node_ids(&head_state);
            if existing.is_empty() {
                next_nodes_val
                    .as_object()
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default()
            } else {
                existing.into_iter().collect()
            }
        };
        stamp_dag_pump_head(
            &mut head_state,
            dag_revision,
            stored_slots,
            active_ids,
            now_ms,
        );

        match project_dispatch_commit(
            cc.storage.client,
            owner,
            &project_path,
            Some(head_rev),
            Some(Value::Object(head_state)),
            changes,
            Some(
                &cc.storage
                    .cmd_id(&format!("verify-node:{node_id}:{attempt}")),
            ),
        ) {
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "project_path": project_path,
                        "node_id": node_id,
                        "verified": ok,
                        "pending_effect_id": persisted_effect_id,
                        "node": next_nodes_val[node_id],
                        "effects": effects_val,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
            Err(err) if err.contains("database_conflict") && attempt < 3 => continue,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error committing DAG verification: {err}"),
                    is_error: true,
                };
            }
        }
    }
    ToolRun::Finished {
        output: "Error: verify_dag_node CAS did not converge".into(),
        is_error: true,
    }
}

pub(super) fn tool_topology_board(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let project_path = effective_project_path(cc, args);
    let (_, head_state) = match load_head(cc, &project_path) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error loading project.dispatch head: {err}"),
                is_error: true,
            };
        }
    };
    let nodes_snap = match load_collection(cc, &project_path, "task_nodes") {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error loading DAG task_nodes: {err}"),
                is_error: true,
            };
        }
    };
    let dag_revision = head_dag_revision(&head_state);
    let (_pump_slots, stored_slots) = resolve_dag_slots(args, &head_state);
    let is_unlimited = stored_slots == 0;
    let active_ids = head_dag_active_node_ids(&head_state);
    let active_nodes_val = if active_ids.is_empty() {
        values_map(&nodes_snap)
    } else {
        let mut map = Map::new();
        for (id, (_, val)) in &nodes_snap.docs {
            if active_ids.contains(id) {
                map.insert(id.clone(), val.clone());
            }
        }
        Value::Object(map)
    };

    match dag_rpc::board_snapshot(&json!({
        "dag_revision": dag_revision,
        "nodes": active_nodes_val,
        "max_parallel_slots": stored_slots,
    })) {
        Ok(mut board) => {
            let slots_json = if is_unlimited {
                Value::Null
            } else {
                json!(stored_slots)
            };
            if let Some(obj) = board.as_object_mut() {
                obj.insert("maxParallelSlots".to_owned(), slots_json.clone());
                obj.insert("unlimited".to_owned(), json!(is_unlimited));
                if let Some(sat) = obj.get_mut("saturation").and_then(Value::as_object_mut) {
                    sat.insert("maxParallelSlots".to_owned(), slots_json);
                    sat.insert("unlimited".to_owned(), json!(is_unlimited));
                }
            }
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "project_path": project_path,
                    "dag_revision": dag_revision,
                    "max_parallel_slots": if is_unlimited { Value::Null } else { json!(stored_slots) },
                    "unlimited": is_unlimited,
                    "board": board,
                })
                .to_string(),
                is_error: false,
            }
        }
        Err(err) => {
            let map = err.to_response_map();
            ToolRun::Finished {
                output: json!({"ok": false, "error": map.get("error_type").unwrap_or(&json!("project_error")), "detail": map.get("error").unwrap_or(&json!(format!("{err:?}")))})
                    .to_string(),
                is_error: true,
            }
        }
    }
}

pub(super) fn tool_pd_dag_mutation(
    cc: &CoordinationContext<'_>,
    tool_name: &str,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_coordinator_or_router(cc, tool_name) {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let project_path = effective_project_path(cc, args);

    for attempt in 0..4u32 {
        let (head_rev, mut head_state) = match load_head(cc, &project_path) {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error loading project.dispatch head: {err}"),
                    is_error: true,
                };
            }
        };
        let nodes_snap = match load_collection(cc, &project_path, "task_nodes") {
            Ok(v) => v,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error loading DAG task_nodes: {err}"),
                    is_error: true,
                };
            }
        };
        let dag_revision = head_dag_revision(&head_state).max(1);
        let (pump_slots, stored_slots) = resolve_dag_slots(args, &head_state);
        let now_ms = now_unix_ms() as i64;

        let mut payload = args.as_object().cloned().unwrap_or_default();
        payload.insert("project_path".into(), json!(project_path));
        payload.insert("dag_revision".into(), json!(dag_revision));
        payload.insert("max_parallel_slots".into(), json!(pump_slots));
        payload.insert("now_ms".into(), json!(now_ms));
        payload.insert("nodes".into(), values_map(&nodes_snap));

        let res = match tool_name {
            "pd_dag_park_redline" => dag_rpc::park_redline(&Value::Object(payload)),
            "pd_dag_resolve_redline" => dag_rpc::resolve_redline(&Value::Object(payload)),
            "pd_dag_cancel_directive" => dag_rpc::cancel_directive(&Value::Object(payload)),
            "pd_dag_watchdog_sweep" => dag_rpc::watchdog_sweep(&Value::Object(payload)),
            other => {
                return ToolRun::Finished {
                    output: format!("Error: unknown DAG mutation tool {other}"),
                    is_error: true,
                };
            }
        };
        let mut updated = match res {
            Ok(v) => v,
            Err(err) => {
                let map = err.to_response_map();
                return ToolRun::Finished {
                    output: json!({"ok": false, "error": map.get("error_type").unwrap_or(&json!("project_error")), "detail": map.get("error").unwrap_or(&json!(format!("{err:?}")))})
                        .to_string(),
                    is_error: true,
                };
            }
        };
        let mut next_nodes_val = updated["nodes"].take();
        let effects_val = updated.get("effects").cloned().unwrap_or(Value::Null);
        let mut extra_changes = Vec::new();
        let persisted_effect_id = if effects_val.is_object() {
            match bind_and_persist_dag_effects(
                cc,
                &project_path,
                &mut head_state,
                &mut next_nodes_val,
                &effects_val,
                &mut extra_changes,
            ) {
                Ok(id) => id,
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error preparing {tool_name} dispatch effects: {err}"),
                        is_error: true,
                    };
                }
            }
        } else {
            None
        };
        updated["nodes"] = next_nodes_val.clone();
        let mut changes = diff_collection_changes("task_nodes", &nodes_snap, &next_nodes_val);
        changes.extend(extra_changes);
        if changes.is_empty() {
            return ToolRun::Finished {
                output: json!({"ok": true, "project_path": project_path, "result": updated})
                    .to_string(),
                is_error: false,
            };
        }
        let active_ids: Vec<String> = {
            let existing = head_dag_active_node_ids(&head_state);
            if existing.is_empty() {
                next_nodes_val
                    .as_object()
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default()
            } else {
                existing.into_iter().collect()
            }
        };
        stamp_dag_pump_head(
            &mut head_state,
            dag_revision,
            stored_slots,
            active_ids,
            now_ms,
        );
        match project_dispatch_commit(
            cc.storage.client,
            owner,
            &project_path,
            Some(head_rev),
            Some(Value::Object(head_state)),
            changes,
            Some(&cc.storage.cmd_id(&format!("{tool_name}:{attempt}"))),
        ) {
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "project_path": project_path,
                        "pending_effect_id": persisted_effect_id,
                        "result": updated,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
            Err(err) if err.contains("database_conflict") && attempt < 3 => continue,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error committing {tool_name}: {err}"),
                    is_error: true,
                };
            }
        }
    }
    ToolRun::Finished {
        output: format!("Error: {tool_name} CAS did not converge"),
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use super::super::coordination_runtime::{binding_key, record_put};
    use super::*;
    use crate::engine::tools::StorageToolContext;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    static AD_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
    const AD_SECRET: &[u8] = b"autonomy-dag-unit-secret-0123456789abc";

    struct AutonomyDb {
        root: PathBuf,
        project_dir: PathBuf,
        lease: Option<std::io::PipeWriter>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner_id: u64,
    }

    impl AutonomyDb {
        fn start(label: &str, owner_id: u64) -> Self {
            use tofu_db::daemon::{serve_supervised, DaemonConfig};
            use tofu_db::engine::Engine;

            let seq = AD_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "tofu-autonomy-dag-{label}-{}-{seq}",
                std::process::id()
            ));
            let db_dir = root.join("db");
            let project_dir = root.join("project");
            std::fs::create_dir_all(&project_dir).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner_id, Some(1), &mut AD_SECRET.to_vec()).unwrap();
            let (reader, lease) = std::io::pipe().unwrap();
            let (ready, mut writer) = std::io::pipe().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                root,
                project_dir,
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
                    AD_SECRET,
                    self.owner_id,
                    Some(1),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for AutonomyDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn role_gates_owner_isolation_and_argument_validation_fail_closed() {
        let db = AutonomyDb::start("gates", 7);
        let client = db.client();
        let proj = normalize_project_path(&db.project_dir.to_string_lossy());

        // Owner mismatch refuses before entry across all autonomy/DAG tools.
        let wrong_owner = StorageToolContext {
            client: &client,
            owner_user_id: 99,
            conversation_id: "conv-ad",
            task_id: "t-ad",
            turn_id: "turn-ad",
            call_id: "c-wrong",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc_wrong = CoordinationContext {
            storage: &wrong_owner,
            workspace: &db.project_dir,
            data_root: Some(&db.root),
            role: SessionRole::GlobalRouterL0,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj),
            channel_outbox_wake: None,
        };
        for run in [
            tool_emit_scoped_directive(&cc_wrong, &json!({})),
            tool_revoke_scoped_directive(&cc_wrong, &json!({})),
            tool_evaluate_decision_proposal(&cc_wrong, &json!({})),
            tool_resolve_decision_proposal(&cc_wrong, &json!({})),
            tool_rework_decision_memo(&cc_wrong, &json!({})),
            tool_admit_dag(&cc_wrong, &json!({})),
            tool_verify_dag_node(&cc_wrong, &json!({})),
            tool_topology_board(&cc_wrong, &json!({})),
            tool_pd_dag_mutation(&cc_wrong, "pd_dag_watchdog_sweep", &json!({})),
        ] {
            match run {
                ToolRun::RefusedBeforeEntry { reason } => {
                    assert!(reason.contains("owner_scope_mismatch"), "{reason}");
                }
                other => panic!("expected owner refusal, got: {other:?}"),
            }
        }

        // L1 coordinator cannot call L0-only directive/resolve tools; L2 worker cannot call DAG tools.
        let storage_ok = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-ad",
            task_id: "t-ad",
            turn_id: "turn-ad",
            call_id: "c-role",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc_l1 = CoordinationContext {
            storage: &storage_ok,
            workspace: &db.project_dir,
            data_root: Some(&db.root),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj),
            channel_outbox_wake: None,
        };
        let ToolRun::RefusedBeforeEntry { reason } = tool_emit_scoped_directive(
            &cc_l1,
            &json!({"target_project_path": proj, "clean_objective": "x"}),
        ) else {
            panic!("L1 must be refused emit_scoped_directive");
        };
        assert!(reason.contains("requires GlobalRouterL0"), "{reason}");

        let ToolRun::RefusedBeforeEntry { reason } =
            tool_resolve_decision_proposal(&cc_l1, &json!({}))
        else {
            panic!("L1 must be refused resolve_decision_proposal");
        };
        assert!(reason.contains("requires GlobalRouterL0"), "{reason}");

        let cc_l2 = CoordinationContext {
            storage: &storage_ok,
            workspace: &db.project_dir,
            data_root: Some(&db.root),
            role: SessionRole::TaskWorkerL2,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj),
            channel_outbox_wake: None,
        };
        let ToolRun::RefusedBeforeEntry { reason } = tool_admit_dag(&cc_l2, &json!({"specs": []}))
        else {
            panic!("L2 worker must be refused admit_dag");
        };
        assert!(reason.contains("not permitted"), "{reason}");

        // Argument validation on L0/L1 roles.
        let cc_l0 = CoordinationContext {
            storage: &storage_ok,
            workspace: &db.project_dir,
            data_root: Some(&db.root),
            role: SessionRole::GlobalRouterL0,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj),
            channel_outbox_wake: None,
        };
        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_emit_scoped_directive(&cc_l0, &json!({}))
        else {
            panic!("missing project_path must error");
        };
        assert!(
            output.contains("requires `target_project_path`"),
            "{output}"
        );

        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_emit_scoped_directive(&cc_l0, &json!({"target_project_path": proj}))
        else {
            panic!("missing objective must error");
        };
        assert!(output.contains("requires `clean_objective`"), "{output}");

        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_admit_dag(&cc_l1, &json!({}))
        else {
            panic!("missing specs must error");
        };
        assert!(output.contains("requires a non-empty `specs`"), "{output}");

        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_pd_dag_mutation(&cc_l1, "pd_dag_nonexistent_op", &json!({}))
        else {
            panic!("unknown mutation op must error");
        };
        assert!(output.contains("unknown DAG mutation tool"), "{output}");
    }

    #[test]
    fn scoped_directive_emit_revoke_and_dag_admit_board_sweep_roundtrip() {
        let db = AutonomyDb::start("roundtrip", 7);
        let client = db.client();
        let proj = normalize_project_path(&db.project_dir.to_string_lossy());

        // Bind the project and create the Coordinator conversation so
        // `emit_scoped_directive` accepts it and wakes the target Coordinator.
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": "conv-lead-1",
                    "user_id": 7,
                    "title": "Project Lead",
                    "created_at": 1_700_000_000_000u64,
                    "settings": {"model": "test-model", "projectPath": proj},
                })
                .as_object(),
                Some("create-conv-lead-1-ad"),
                None,
            )
            .unwrap();
        let bind_key = binding_key(7, &proj);
        record_put(
            &client,
            7,
            COORDINATION_BINDING_NAMESPACE,
            &bind_key,
            json!({"owner": 7, "projectPath": proj, "conversationId": "conv-lead-1"}),
            None,
            "bind-ad-test",
        )
        .unwrap();

        let storage_emit = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-router",
            task_id: "t-router",
            turn_id: "turn-router",
            call_id: "c-emit-1",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc_l0 = CoordinationContext {
            storage: &storage_emit,
            workspace: &db.project_dir,
            data_root: Some(&db.root),
            role: SessionRole::GlobalRouterL0,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj),
            channel_outbox_wake: None,
        };

        let ToolRun::Finished {
            output: emit_out,
            is_error: false,
        } = tool_emit_scoped_directive(
            &cc_l0,
            &json!({
                "target_project_path": proj,
                "clean_objective": "Deliver unit test hardening",
                "constraints": ["Zero sleeps"]
            }),
        )
        else {
            panic!("emit_scoped_directive on bound project must succeed");
        };
        let emitted: Value = serde_json::from_str(&emit_out).unwrap();
        assert_eq!(emitted["ok"], json!(true));
        assert_eq!(emitted["coordinator_conversation_id"], json!("conv-lead-1"));
        assert_eq!(
            emitted["coordinator_woken"],
            json!(true),
            "emit_scoped_directive must wake target Project Coordinator: {emitted}"
        );
        let directive_id = emitted["directive_id"].as_str().unwrap().to_owned();
        let lead_turns = client
            .query(
                "turn.list",
                json!({"conversation_id": "conv-lead-1", "user_id": 7, "include_projection": true})
                    .as_object(),
                None,
                None,
            )
            .unwrap();
        let lead_turns_arr = lead_turns.as_array().unwrap();
        assert!(
            lead_turns_arr.iter().any(|t| {
                t.pointer("/projection/content")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.contains(&directive_id))
            }),
            "target Coordinator must have a live wake turn naming {directive_id}: {lead_turns}"
        );

        // Admit a 2-node DAG (B depends on A), inspect topology board, and run watchdog sweep.
        let storage_dag = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-lead-1",
            task_id: "t-lead-1",
            turn_id: "turn-lead-1",
            call_id: "c-dag-1",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc_l1 = CoordinationContext {
            storage: &storage_dag,
            workspace: &db.project_dir,
            data_root: Some(&db.root),
            role: SessionRole::ProjectCoordinatorL1,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj),
            channel_outbox_wake: None,
        };

        let ToolRun::Finished {
            output: dag_out,
            is_error: false,
        } = tool_admit_dag(
            &cc_l1,
            &json!({
                "source_directive_id": directive_id,
                "specs": [
                    {
                        "nodeId": "n-build",
                        "title": "Build core",
                        "promptSpec": "Build core workspace crates cleanly",
                        "dependsOn": [],
                        "readScopes": ["src/core"],
                        "writeScopes": ["src/core"],
                        "acceptanceChecks": ["cargo check"]
                    },
                    {
                        "nodeId": "n-test",
                        "title": "Run tests",
                        "promptSpec": "Run core unit test suite",
                        "dependsOn": ["n-build"],
                        "readScopes": ["src/core"],
                        "writeScopes": ["tests"],
                        "acceptanceChecks": ["cargo test"]
                    }
                ]
            }),
        )
        else {
            panic!("admit_dag must succeed");
        };
        let dag_val: Value = serde_json::from_str(&dag_out).unwrap();
        assert_eq!(dag_val["ok"], json!(true));
        assert_eq!(dag_val["dag_revision"], 1);

        let ToolRun::Finished {
            output: board_out,
            is_error: false,
        } = tool_topology_board(&cc_l1, &json!({}))
        else {
            panic!("topology_board must succeed");
        };
        let board_val: Value = serde_json::from_str(&board_out).unwrap();
        assert_eq!(board_val["ok"], json!(true));
        assert_eq!(board_val["dag_revision"], 1);
        assert_eq!(board_val["unlimited"], json!(true));
        assert_eq!(board_val["max_parallel_slots"], Value::Null);
        assert_eq!(board_val["board"]["maxParallelSlots"], Value::Null);
        assert_eq!(board_val["board"]["unlimited"], json!(true));
        assert_eq!(
            board_val["board"]["saturation"]["maxParallelSlots"],
            Value::Null
        );
        assert_eq!(board_val["board"]["saturation"]["unlimited"], json!(true));
        assert!(
            !board_out.contains("18446744073709551615"),
            "topology_board must NEVER serialize usize::MAX: {board_out}"
        );

        let ToolRun::Finished {
            output: sweep_out,
            is_error: false,
        } = tool_pd_dag_mutation(&cc_l1, "pd_dag_watchdog_sweep", &json!({}))
        else {
            panic!("pd_dag_watchdog_sweep must succeed");
        };
        assert!(sweep_out.contains("\"ok\":true"), "{sweep_out}");

        // Revoke the directive cleanly via L0.
        let storage_rev = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-router",
            task_id: "t-router",
            turn_id: "turn-router",
            call_id: "c-revoke-1",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cc_l0_rev = CoordinationContext {
            storage: &storage_rev,
            workspace: &db.project_dir,
            data_root: Some(&db.root),
            role: SessionRole::GlobalRouterL0,
            registry: None,
            human_gates: None,
            bound_project_path: Some(&proj),
            channel_outbox_wake: None,
        };
        let ToolRun::Finished {
            output: rev_out,
            is_error: false,
        } = tool_revoke_scoped_directive(
            &cc_l0_rev,
            &json!({"directive_id": directive_id, "project_path": proj, "reason": "completed"}),
        )
        else {
            panic!("revoke_scoped_directive must succeed");
        };
        assert!(rev_out.contains("\"ok\":true"), "{rev_out}");
    }
}
