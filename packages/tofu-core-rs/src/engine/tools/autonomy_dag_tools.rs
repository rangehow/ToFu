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

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};
use tofu_channels_router::router::autonomy_rpc;
use tofu_project::dag_rpc;

use super::coordination_runtime::{
    effective_project_path, normalize_project_path, now_unix_ms, project_dispatch_commit,
    project_dispatch_get, project_dispatch_list, project_dispatch_projects, record_list,
    router_home_path, watchdog_home_path, CoordinationContext, COORDINATION_BINDING_NAMESPACE,
};
use super::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

const DEFAULT_MAX_PARALLEL_SLOTS: usize = 4;

struct DispatchCollectionSnapshot {
    docs: BTreeMap<String, (u64, Value)>,
}

fn load_collection(
    cc: &CoordinationContext<'_>,
    project_path: &str,
    collection: &str,
) -> Result<DispatchCollectionSnapshot, String> {
    let owner = cc.storage.owner_user_id;
    let rows = project_dispatch_list(cc.storage.client, owner, project_path, collection, None, 64)?;
    let mut docs = BTreeMap::new();
    for row in rows {
        let raw_key = row["key"].as_str().unwrap_or("");
        let Some(id) = raw_key.rsplit(':').next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let doc = project_dispatch_get(cc.storage.client, owner, project_path, collection, id)?;
        if let Some(val) = doc.get("value").filter(|v| v.is_object()) {
            let ver = doc.get("version").and_then(Value::as_u64).unwrap_or(0);
            docs.insert(id.to_owned(), (ver, val.clone()));
        }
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
                output: json!({"ok": false, "error": err.code, "detail": err.message}).to_string(),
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
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "project_path": target_project,
                        "directive_id": directive_id,
                        "directive": directive,
                        "receipt": result["receipt"],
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
                output: json!({"ok": false, "error": err.code, "detail": err.message}).to_string(),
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
        let dag_revision = head_state
            .get("dagRevision")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1);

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
                let ctx_sha = dag_rpc::board_snapshot(&json!({
                    "dag_revision": dag_revision,
                    "nodes": values_map(&nodes_snap),
                    "max_parallel_slots": DEFAULT_MAX_PARALLEL_SLOTS,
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
                    output: json!({"ok": false, "error": err.code, "detail": err.message})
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
                output: json!({"ok": false, "error": err.code, "detail": err.message}).to_string(),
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
                output: json!({"ok": false, "error": err.code, "detail": err.message}).to_string(),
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

pub(super) fn tool_admit_dag(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_coordinator_or_router(cc, "admit_dag") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let project_path = effective_project_path(cc, args);
    let Some(specs) = args
        .get("specs")
        .or_else(|| args.get("nodes"))
        .filter(|v| v.is_array())
    else {
        return ToolRun::Finished {
            output:
                "Error: admit_dag requires a non-empty `specs` array of DAG node specifications"
                    .into(),
            is_error: true,
        };
    };
    let max_parallel_slots = args
        .get("max_parallel_slots")
        .or_else(|| args.get("maxParallelSlots"))
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 32))
        .unwrap_or(DEFAULT_MAX_PARALLEL_SLOTS);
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
        let current_dag_rev = head_state
            .get("dagRevision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let next_dag_rev = args
            .get("dag_revision")
            .and_then(Value::as_u64)
            .filter(|r| *r > current_dag_rev)
            .unwrap_or(current_dag_rev + 1);
        let now_ms = now_unix_ms() as i64;

        let mut payload = json!({
            "project_path": project_path,
            "dag_revision": next_dag_rev,
            "max_parallel_slots": max_parallel_slots,
            "now_ms": now_ms,
            "specs": specs,
        });
        if let Some(dir_id) = source_directive_id {
            payload["source_directive_id"] = json!(dir_id);
        }
        if !nodes_snap.docs.is_empty() {
            payload["previous_nodes"] = values_map(&nodes_snap);
        }

        let compiled = match dag_rpc::compile_and_pump(&payload) {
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

        let mut changes = diff_collection_changes("task_nodes", &nodes_snap, &compiled["nodes"]);
        let rev_id = format!("rev:{next_dag_rev:08}");
        changes.push(json!({
            "collection": "dag_revisions",
            "id": rev_id,
            "expected_version": 0,
            "value": {
                "dagRevision": next_dag_rev,
                "sourceDirectiveId": source_directive_id,
                "maxParallelSlots": max_parallel_slots,
                "admittedAtMs": now_ms,
                "nodeCount": compiled["nodes"].as_object().map(Map::len).unwrap_or(0),
            },
        }));
        head_state.insert("dagRevision".into(), json!(next_dag_rev));
        head_state.insert("maxParallelSlots".into(), json!(max_parallel_slots));
        head_state.insert("dagUpdatedAtMs".into(), json!(now_ms));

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
                        "nodes": compiled["nodes"],
                        "effects": compiled["effects"],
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
        let (head_rev, head_state) = match load_head(cc, &project_path) {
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
        let dag_revision = head_state
            .get("dagRevision")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1);
        let max_parallel_slots = head_state
            .get("maxParallelSlots")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_MAX_PARALLEL_SLOTS);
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
            "max_parallel_slots": max_parallel_slots,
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

        let verified = match dag_rpc::on_verified(&verify_payload) {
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

        let changes = diff_collection_changes("task_nodes", &nodes_snap, &verified["nodes"]);
        let mut next_head = head_state.clone();
        next_head.insert("dagUpdatedAtMs".into(), json!(now_ms));

        match project_dispatch_commit(
            cc.storage.client,
            owner,
            &project_path,
            Some(head_rev),
            Some(Value::Object(next_head)),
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
                        "node": verified["nodes"][node_id],
                        "effects": verified["effects"],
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
    let dag_revision = head_state
        .get("dagRevision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let max_parallel_slots = args
        .get("max_parallel_slots")
        .and_then(Value::as_u64)
        .or_else(|| head_state.get("maxParallelSlots").and_then(Value::as_u64))
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_MAX_PARALLEL_SLOTS);

    match dag_rpc::board_snapshot(&json!({
        "dag_revision": dag_revision,
        "nodes": values_map(&nodes_snap),
        "max_parallel_slots": max_parallel_slots,
    })) {
        Ok(board) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "project_path": project_path,
                "dag_revision": dag_revision,
                "board": board,
            })
            .to_string(),
            is_error: false,
        },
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
        let dag_revision = head_state
            .get("dagRevision")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1);
        let max_parallel_slots = head_state
            .get("maxParallelSlots")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_MAX_PARALLEL_SLOTS);
        let now_ms = now_unix_ms() as i64;

        let mut payload = args.as_object().cloned().unwrap_or_default();
        payload.insert("project_path".into(), json!(project_path));
        payload.insert("dag_revision".into(), json!(dag_revision));
        payload.insert("max_parallel_slots".into(), json!(max_parallel_slots));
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
        let updated = match res {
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
        let changes = diff_collection_changes("task_nodes", &nodes_snap, &updated["nodes"]);
        if changes.is_empty() {
            return ToolRun::Finished {
                output: json!({"ok": true, "project_path": project_path, "result": updated})
                    .to_string(),
                is_error: false,
            };
        }
        head_state.insert("dagUpdatedAtMs".into(), json!(now_ms));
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
                    output: json!({"ok": true, "project_path": project_path, "result": updated})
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
        lease: Option<std::os::unix::net::UnixStream>,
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
            human_gates: None,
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
            human_gates: None,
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
            human_gates: None,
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
            human_gates: None,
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

        // Bind the project so `emit_scoped_directive` accepts it as a bound target.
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
            human_gates: None,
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
        let directive_id = emitted["directive_id"].as_str().unwrap().to_owned();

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
            human_gates: None,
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
            human_gates: None,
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
