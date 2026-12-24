//! Explicit local detachment and publication to the owner's saved conversation.

use std::process::{Child, ExitStatus};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tofu_storage_client::{StorageBackend, StorageV2Client};
use tofu_tasks::background::build_background_completion_envelope;

use super::command::{CommandOutcome, CommandSpec};
#[cfg(target_os = "linux")]
use super::command_background_records::Record;
use super::command_services::CommandServiceLease;
use super::ProductionToolPort;
use crate::engine::cancel::CancelToken;
use crate::engine::resident::BackgroundCommandHandle;
use crate::engine::types::ToolRun;

pub(super) fn missing_destination() -> ToolRun {
    ToolRun::RefusedBeforeEntry {
        reason: "Error (no_saved_conversation): Background command completion requires a Turn in its own saved conversation. Run the command without background:true, or use a stateful PTY session via run_command(pty=true, session_id=...) for interactive/persistent shells.".into(),
    }
}

pub(in crate::engine) fn kill_specification() -> Value {
    json!({"type":"function","function":{
        "name":"kill",
        "description":"Stop a local background command by its handle in the originating conversation.",
        "parameters":{"type":"object","properties":{
            "id":{"type":"string"},
            "ids":{"type":"array","items":{"type":"string"}},
            "command_id":{"type":"string","description":"Legacy spelling for id."}
        }}
    }})
}

pub(in crate::engine) fn permits_stop(context: &Map<String, Value>) -> bool {
    cfg!(target_os = "linux")
        && ProductionToolPort::permits_owner_conversation_tools(context)
        && !context
            .get("disabledTools")
            .or_else(|| context.get("disabled_tools"))
            .and_then(Value::as_array)
            .is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name == "kill" || name == "kill_background_command")
            })
}

pub(in crate::engine) const BACKGROUND_POLL_WAIT_CAP_S: u64 = 1500;

pub(in crate::engine) fn poll_specification() -> Value {
    json!({"type":"function","function":{
        "name":"poll",
        "description":"Read or wait on delegated Workers, independent review loops (review-loop-*), project DAG nodes, background commands, and Swarm members in this conversation.",
        "parameters":{"type":"object","properties":{
            "id":{"type":"string"},
            "ids":{"type":"array","items":{"type":"string"}},
            "swarm_run_id":{"type":"string","description":"Optional Swarm run id returned by spawn_agents to scope Swarm polling."},
            "command_id":{"type":"string","description":"Legacy spelling for id."},
            "wait_s":{"type":"integer","minimum":0,"maximum":BACKGROUND_POLL_WAIT_CAP_S,"default":0},
            "mode":{"enum":["any","all"],"description":"Wait for any handle or all handles. Defaults to any."}
        }}
    }})
}

pub(in crate::engine) fn permits_poll(context: &Map<String, Value>) -> bool {
    cfg!(target_os = "linux")
        && ProductionToolPort::permits_owner_conversation_tools(context)
        && !context
            .get("disabledTools")
            .or_else(|| context.get("disabled_tools"))
            .and_then(Value::as_array)
            .is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name == "poll" || name == "check_background_command")
            })
}

/// Returns `true` when `cancel` must abort a polling tool immediately instead
/// of returning a clean snapshot with `interrupted_by_quiesce`.
///
/// While the host registry is quiescing for a planned restart, pause-class
/// cancellations (`planned_restart`, `server_shutdown`, etc.) yield a normal
/// snapshot so the owning session settles the tool and checkpoints cleanly;
/// user aborts and all non-restart cancellations always report `Cancelled`.
fn cancel_precedes_quiesce(cancel: &CancelToken, quiescing: bool) -> bool {
    cancel.is_cancelled()
        && (!quiescing
            || !cancel
                .reason()
                .as_deref()
                .is_some_and(super::super::abort::is_pause))
}

pub(super) fn poll(
    port: &ProductionToolPort,
    call_id: &str,
    name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let requested_ids: Vec<String> = {
        let mut out = Vec::new();
        if let Some(id) = args
            .get("id")
            .or_else(|| args.get("assignment_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            out.push(id.trim().to_owned());
        }
        if let Some(arr) = args.get("ids").and_then(Value::as_array) {
            for item in arr {
                if let Some(id) = item.as_str().filter(|s| !s.trim().is_empty()) {
                    out.push(id.trim().to_owned());
                }
            }
        }
        out
    };
    let review_loop_ids: Vec<String> = requested_ids
        .iter()
        .filter(|id| tofu_turn_lifecycle::review_loops::is_loop_id(&json!(id)))
        .cloned()
        .collect();
    if !review_loop_ids.is_empty() && review_loop_ids.len() != requested_ids.len() {
        return ToolRun::Finished {
            output: "Error (mixed_poll_ids): Do not mix review-loop-* IDs with Worker assignment IDs in one poll call; poll review loops on their own.".into(),
            is_error: true,
        };
    }
    let requested_run = args
        .get("swarm_run_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_worker_or_review_id = !review_loop_ids.is_empty()
        || requested_ids
            .iter()
            .any(|id| id.starts_with("asgn-") || id.starts_with("worker-"));
    // Route explicit Swarm polls (or Coordinator/Worker polls naming Swarm agent IDs)
    // through Swarm observation even when `command_background_root` is absent.
    if let Some(client) = &port.storage_client {
        if !port.conversation_id.is_empty()
            && !has_worker_or_review_id
            && (port.session_role.is_coordination_role()
                || port.session_role == super::tool_role_policy::SessionRole::TaskWorkerL2)
        {
            let explicit_swarm_poll = requested_run.is_some();
            let matches_swarm_id = !requested_ids.is_empty() && {
                let sctx = super::storage_tools::StorageToolContext {
                    client,
                    owner_user_id: port.owner_user_id,
                    conversation_id: &port.conversation_id,
                    task_id: &port.task_id,
                    turn_id: &port.task_id,
                    call_id: "",
                    frame_id: 0,
                    pending_subframe_folds: None,
                };
                let swarms = super::swarm_current::read_matching_swarms(
                    &sctx,
                    requested_run,
                    port.live_swarm_sessions(),
                )
                .ok();
                requested_ids.iter().any(|id| {
                    !resolve_swarm_poll_matches(&sctx, swarms.as_deref(), requested_run, id, cancel)
                        .is_empty()
                })
            };
            if explicit_swarm_poll || matches_swarm_id {
                return poll_swarm_only(port, client, args, &requested_ids, requested_run, cancel);
            }
        }
    }
    let looks_like_worker_poll =
        port.session_role.is_coordination_role() || has_worker_or_review_id;
    if looks_like_worker_poll {
        if let Some(client) = &port.storage_client {
            let wait_s = args
                .get("wait_s")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(BACKGROUND_POLL_WAIT_CAP_S);
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("any");
            let deadline = Instant::now() + Duration::from_secs(wait_s);
            #[cfg(target_os = "linux")]
            let subscription = (wait_s > 0)
                .then(|| {
                    let scope =
                        crate::engine::resident::BackgroundCommandScope::from_storage(client)?;
                    port.registry.as_ref().map(|registry| {
                        registry.background_poll_events.subscribe(
                            port.owner_user_id,
                            &port.conversation_id,
                            scope,
                            &port.task_id,
                        )
                    })
                })
                .flatten();
            #[cfg(target_os = "linux")]
            let _cancel_wake = subscription
                .as_ref()
                .map(|waiter| cancel.on_cancel(waiter.cancel_waker()));
            loop {
                let quiescing = port
                    .registry
                    .as_ref()
                    .is_some_and(|registry| registry.is_quiescing());
                if cancel_precedes_quiesce(cancel, quiescing) {
                    return ToolRun::Cancelled { entered: true };
                }
                let (mut snapshot, done, is_error) = if !review_loop_ids.is_empty() {
                    let snap = super::coordination_runtime::poll_review_loops(
                        client,
                        port.owner_user_id,
                        &port.conversation_id,
                        port.data_root.as_deref(),
                        &review_loop_ids,
                    );
                    let loops = snap["review_loops"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let has_errors = snap
                        .get("errors")
                        .and_then(Value::as_array)
                        .is_some_and(|errs| !errs.is_empty());
                    let loops_empty = loops.is_empty();
                    let is_terminal = |item: &Value| {
                        matches!(item["status"].as_str(), Some("passed" | "impasse"))
                    };
                    let finished = if has_errors || loops_empty {
                        true
                    } else if mode == "all" {
                        loops.iter().all(is_terminal)
                    } else {
                        loops.iter().any(is_terminal)
                    };
                    (snap, finished, has_errors && loops_empty)
                } else {
                    let mut snap = super::coordination_runtime::poll_delegated_workers(
                        client,
                        port.owner_user_id,
                        &port.conversation_id,
                        &requested_ids,
                    );
                    let mut swarm_rows: Vec<Value> = Vec::new();
                    if requested_ids.is_empty() && !port.conversation_id.is_empty() {
                        let sctx = super::storage_tools::StorageToolContext {
                            client,
                            owner_user_id: port.owner_user_id,
                            conversation_id: &port.conversation_id,
                            task_id: &port.task_id,
                            turn_id: &port.task_id,
                            call_id: "",
                            frame_id: 0,
                            pending_subframe_folds: None,
                        };
                        if let Ok(swarms) = super::swarm_current::read_matching_swarms(
                            &sctx,
                            None,
                            port.live_swarm_sessions(),
                        ) {
                            for swarm in &swarms {
                                #[cfg(target_os = "linux")]
                                if let Some(ref waiter) = subscription {
                                    waiter.bind_swarm(&swarm.key, &swarm.run_id);
                                }
                                swarm_rows.extend(swarm.agents());
                            }
                            if !swarm_rows.is_empty() {
                                if let Some(obj) = snap.as_object_mut() {
                                    obj.insert(
                                        "swarm_agents".to_owned(),
                                        Value::Array(swarm_rows.clone()),
                                    );
                                }
                            }
                        }
                    }
                    let workers = snap["workers"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    let dag_nodes = snap["dag_nodes"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let dag_node_active = |entry: &Value| {
                        matches!(
                            entry
                                .pointer("/node/state/status")
                                .and_then(Value::as_str)
                                .unwrap_or(""),
                            "pending" | "admitting" | "running" | "verifying" | "parked_redline"
                        )
                    };
                    let swarm_settled = |entry: &Value| {
                        matches!(
                            entry["status"].as_str(),
                            Some("completed" | "failed" | "cancelled" | "stopped" | "aborted")
                        )
                    };
                    let worker_active = |w: &Value| {
                        matches!(
                            w["status"].as_str(),
                            Some("running" | "pending" | "waiting_dependencies")
                        )
                    };
                    let finished =
                        if workers.is_empty() && dag_nodes.is_empty() && swarm_rows.is_empty() {
                            true
                        } else if mode == "all" {
                            workers.iter().all(|w| !worker_active(w))
                                && dag_nodes.iter().all(|n| !dag_node_active(n))
                                && swarm_rows.iter().all(swarm_settled)
                        } else {
                            workers.iter().any(|w| !worker_active(w))
                                || dag_nodes.iter().any(|n| !dag_node_active(n))
                                || swarm_rows.iter().any(swarm_settled)
                        };
                    (snap, finished, false)
                };
                let steer_waiting = port.registry.as_ref().is_some_and(|registry| {
                    registry.has_pending_steer(
                        port.owner_user_id,
                        &port.task_id,
                        &port.conversation_id,
                    )
                });
                let quiescing = port
                    .registry
                    .as_ref()
                    .is_some_and(|registry| registry.is_quiescing());
                if cancel_precedes_quiesce(cancel, quiescing) {
                    return ToolRun::Cancelled { entered: true };
                }
                if done || steer_waiting || quiescing || Instant::now() >= deadline {
                    if steer_waiting {
                        if let Some(obj) = snapshot.as_object_mut() {
                            obj.insert("interrupted_by_steer".to_owned(), json!(true));
                        }
                    }
                    if quiescing {
                        if let Some(obj) = snapshot.as_object_mut() {
                            obj.insert("interrupted_by_quiesce".to_owned(), json!(true));
                        }
                    }
                    return ToolRun::Finished {
                        output: snapshot.to_string(),
                        is_error,
                    };
                }
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(1));
                #[cfg(target_os = "linux")]
                if let Some(ref waiter) = subscription {
                    waiter.wait(remaining);
                } else {
                    thread::sleep(remaining);
                }
                #[cfg(not(target_os = "linux"))]
                thread::sleep(remaining);
            }
        }
    }
    #[cfg(target_os = "linux")]
    if port.command_poll_allowed {
        if let Ok(delivery) = Delivery::owned(port) {
            return poll_owned(port, call_id, &delivery, name, args, cancel);
        }
    }
    if let Some(client) = &port.storage_client {
        if !port.conversation_id.is_empty()
            && port.session_role != super::tool_role_policy::SessionRole::Watchdog
            && name != "check_background_command"
        {
            return poll_swarm_only(port, client, args, &requested_ids, requested_run, cancel);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (port, call_id, name, args);
    ToolRun::RefusedBeforeEntry {
        reason: "Background command snapshots require the owning saved conversation.".into(),
    }
}

/// Project one raw `swarm.run_results.v1` record owned by `ctx` into the
/// canonical `poll` member snapshot JSON (matching `swarm_archive::read`).
fn project_archived_swarm_member(
    ctx: &super::storage_tools::StorageToolContext<'_>,
    value: &serde_json::Map<String, Value>,
) -> Option<(String, String, Value)> {
    let owner = i64::try_from(ctx.owner_user_id).ok()?;
    let run = value.get("swarmRunId").and_then(Value::as_str)?;
    let agent = value.get("agentId").and_then(Value::as_str)?;
    if !tofu_storage_client::swarm_archive::matches_identity(value, owner, run, agent) {
        return None;
    }
    let stored_tenant = value.get("tenantId").unwrap_or(&Value::Null);
    let tenant_matches = match ctx.client.tenant_id() {
        Some(tenant) => {
            stored_tenant.as_u64() == Some(tenant)
                || stored_tenant
                    .as_str()
                    .is_some_and(|text| text == tenant.to_string())
        }
        None => stored_tenant.is_null() || stored_tenant == "",
    };
    if !tenant_matches
        || value.get("conversationId").and_then(Value::as_str) != Some(ctx.conversation_id)
    {
        return None;
    }
    let persisted = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let result = &value["result"];
    let answer = result["final_answer"].as_str().unwrap_or("");
    let result_status = result["status"].as_str().unwrap_or("");
    let failures = ["failed", "cancelled", "aborted", "stalled", "interrupted"];
    let status = if failures.contains(&persisted) {
        persisted
    } else if persisted != "completed" {
        "unknown"
    } else if failures.contains(&result_status) {
        result_status
    } else if ["error_message", "contract_error"]
        .into_iter()
        .any(|field| {
            result[field]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        })
    {
        "failed"
    } else if (result_status.is_empty() || result_status == "completed") && !answer.is_empty() {
        "completed"
    } else {
        "unknown"
    };
    let mut output = json!({
        "status": "ok",
        "found": true,
        "source": "run_record",
        "recovered": true,
        "agent_id": agent,
        "swarm_run_id": run,
        "agent_status": status,
        "persisted_status": persisted,
        "final_answer": if status == "completed" { answer } else { "" },
    });
    if status != "completed" && !answer.is_empty() {
        output["partial_output"] = json!(answer);
    }
    for field in ["role", "objective"] {
        if let Some(text) = value.get(field).and_then(Value::as_str) {
            output[field] = json!(text);
        }
    }
    for field in [
        "error_message",
        "contract_error",
        "recovery_reason",
        "rounds_used",
        "model",
        "runtime",
        "usage",
        "project_path",
        "workspace",
        "branch",
        "base_commit",
        "head_commit",
        "diff_stat",
        "changed_files",
        "dirty_files",
        "landed",
        "landed_sha",
        "land_error",
    ] {
        if let Some(item) = result.get(field).filter(|v| !v.is_null()) {
            output[field] = item.clone();
        }
    }
    Some((run.to_owned(), agent.to_owned(), output))
}

/// Resolve one polled `id` against live Swarm sessions (matching either a
/// member `agent_id` OR a Swarm `run_id` / `swarm_key`, returning all members
/// when a `run_id` matches) and falling back to durable `swarm.run_results.v1`
/// archive records even when `requested_run` was omitted.
///
/// Each returned tuple is `(swarm_key, run_id, agent_id, member_snapshot)`.
fn resolve_swarm_poll_matches(
    ctx: &super::storage_tools::StorageToolContext<'_>,
    swarms: Option<&[super::swarm_current::CurrentSwarm]>,
    requested_run: Option<&str>,
    id: &str,
    cancel: &CancelToken,
) -> Vec<(String, String, String, Value)> {
    // 1. Live member match (`agent_id == id`).
    if let Some(list) = swarms {
        if let Some(hit) = list.iter().find_map(|s| {
            s.member(id)
                .map(|m| (s.key.clone(), s.run_id.clone(), id.to_owned(), m))
        }) {
            return vec![hit];
        }
        // 2. Live Swarm run match (`run_id == id` or `swarm_key == id`): return all members.
        if let Some(swarm) = list.iter().find(|s| s.run_id == id || s.key == id) {
            let mut members = Vec::new();
            for agent_row in swarm.agents() {
                if let Some(agent_id) = agent_row["agent_id"].as_str() {
                    if let Some(m) = swarm.member(agent_id) {
                        members.push((
                            swarm.key.clone(),
                            swarm.run_id.clone(),
                            agent_id.to_owned(),
                            m,
                        ));
                    }
                }
            }
            if !members.is_empty() {
                return members;
            }
        }
    }

    // 3. Direct archive lookup when `swarm_run_id` was explicitly supplied.
    if let Some(run_id) = requested_run {
        if let Ok(Some(val)) = super::swarm_archive::read(ctx, run_id, id, cancel) {
            return vec![(String::new(), run_id.to_owned(), id.to_owned(), val)];
        }
    }

    // 4. Archive fallback without requiring explicit `swarm_run_id`:
    //    (a) Exact run prefix `{owner}:{sha256(id)}:` when `id` is a `swarm_run_id`
    //        (returns every archived member of that run).
    //    (b) Owner-scoped prefix `{owner}:` filtered to `conversationId` +
    //        `agentId == id` (returns the most recently recorded archived member).
    if ctx.conversation_id.is_empty() || ctx.owner_user_id != ctx.client.owner_id() {
        return Vec::new();
    }
    let Ok(owner) = i64::try_from(ctx.owner_user_id) else {
        return Vec::new();
    };
    let run_prefix = format!("{owner}:{}:", tofu_bytes_util::sha256_hex(id.as_bytes()));
    let list_by_prefix = |prefix: &str| -> Vec<Value> {
        let req = json!({
            "namespace": tofu_storage_client::swarm_archive::NAMESPACE,
            "prefix": prefix,
            "user_id": owner,
            "include_value": true,
            "limit": 200,
        });
        ctx.client
            .query("record.list", req.as_object(), None, None)
            .ok()
            .and_then(|listed| {
                listed
                    .as_array()
                    .or_else(|| listed.get("items").and_then(Value::as_array))
                    .cloned()
            })
            .unwrap_or_default()
    };

    let mut run_matches: Vec<(String, String, String, Value)> = Vec::new();
    for row in list_by_prefix(&run_prefix) {
        if let Some(obj) = row.get("value").and_then(Value::as_object) {
            if let Some((run_id, agent_id, snap)) = project_archived_swarm_member(ctx, obj) {
                if run_id == id {
                    run_matches.push((String::new(), run_id, agent_id, snap));
                }
            }
        }
    }
    if !run_matches.is_empty() {
        run_matches.sort_by(|a, b| a.2.cmp(&b.2));
        return run_matches;
    }

    let owner_prefix = format!("{owner}:");
    let mut best_agent: Option<(u64, String, String, Value)> = None;
    for row in list_by_prefix(&owner_prefix) {
        if let Some(obj) = row.get("value").and_then(Value::as_object) {
            if obj.get("agentId").and_then(Value::as_str) != Some(id) {
                continue;
            }
            if let Some(want_run) = requested_run {
                if obj.get("swarmRunId").and_then(Value::as_str) != Some(want_run) {
                    continue;
                }
            }
            let recorded_at = obj
                .get("recordedAtMs")
                .and_then(Value::as_u64)
                .or_else(|| row.get("updated_at_ms").and_then(Value::as_u64))
                .unwrap_or(0);
            if let Some((run_id, agent_id, snap)) = project_archived_swarm_member(ctx, obj) {
                if best_agent
                    .as_ref()
                    .is_none_or(|(prev_ts, _, _, _)| recorded_at >= *prev_ts)
                {
                    best_agent = Some((recorded_at, run_id, agent_id, snap));
                }
            }
        }
    }
    best_agent
        .into_iter()
        .map(|(_, run_id, agent_id, snap)| (String::new(), run_id, agent_id, snap))
        .collect()
}

/// Poll and optionally event-wait (`wait_s > 0`) on Swarm members without
/// requiring an ordinary chat `command_background_root`. Enables Coordinators
/// (`GlobalRouterL0`, `AttendedCoordinator`, `ProjectCoordinatorL1`) and
/// `TaskWorkerL2` to wait on parallel Swarm sub-agents with instant Condvar wakes.
fn poll_swarm_only(
    port: &ProductionToolPort,
    storage: &Arc<StorageV2Client>,
    args: &Value,
    requested_ids: &[String],
    requested_run: Option<&str>,
    cancel: &CancelToken,
) -> ToolRun {
    use tofu_tasks::background;

    let conversation = &port.conversation_id;
    let sctx = || super::storage_tools::StorageToolContext {
        client: storage,
        owner_user_id: port.owner_user_id,
        conversation_id: conversation,
        task_id: &port.task_id,
        turn_id: &port.task_id,
        call_id: "",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    if requested_ids.is_empty() {
        let swarms = super::swarm_current::read_matching_swarms(
            &sctx(),
            requested_run,
            port.live_swarm_sessions(),
        );
        let agents: Vec<Value> = swarms
            .as_ref()
            .map(|list| list.iter().flat_map(|s| s.agents()).collect())
            .unwrap_or_default();
        let mut output = background::format_poll_dashboard(&[], &agents, &[]);
        if let Err(err) = swarms {
            if err.code != "database_unsupported" {
                output.push_str(&format!("\nSwarm status unavailable ({}).", err.code));
            }
        }
        return ToolRun::Finished {
            output,
            is_error: false,
        };
    }

    let wait_s = background::coerce_wait_s(args, BACKGROUND_POLL_WAIT_CAP_S as f64);
    let deadline = Instant::now() + std::time::Duration::from_secs_f64(wait_s);
    let wait_all = args["mode"] == "all";
    #[cfg(target_os = "linux")]
    let subscription = (wait_s > 0.0)
        .then(|| {
            let scope = crate::engine::resident::BackgroundCommandScope::from_storage(storage)?;
            port.registry.as_ref().map(|registry| {
                registry.background_poll_events.subscribe(
                    port.owner_user_id,
                    conversation,
                    scope,
                    &port.task_id,
                )
            })
        })
        .flatten();
    #[cfg(target_os = "linux")]
    let _cancel_wake = subscription
        .as_ref()
        .map(|waiter| cancel.on_cancel(waiter.cancel_waker()));
    let mut rechecked_after_owner_exit = false;
    #[cfg(target_os = "linux")]
    let mut bound_keys: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();

    let (snapshots, pending_input, owner_missing, quiesced, swarm_error) = loop {
        let quiescing = port
            .registry
            .as_ref()
            .is_some_and(|registry| registry.is_quiescing());
        if cancel_precedes_quiesce(cancel, quiescing) {
            return ToolRun::Cancelled { entered: true };
        }
        let ctx = sctx();
        let swarms_res = super::swarm_current::read_matching_swarms(
            &ctx,
            requested_run,
            port.live_swarm_sessions(),
        );
        let swarms = swarms_res.as_deref().ok();
        let mut snapshots: Vec<Vec<(String, String, String, Value)>> =
            Vec::with_capacity(requested_ids.len());
        for id in requested_ids {
            snapshots.push(resolve_swarm_poll_matches(
                &ctx,
                swarms,
                requested_run,
                id,
                cancel,
            ));
        }
        let swarm_error = swarms_res
            .as_ref()
            .err()
            .filter(|err| err.code != "database_unsupported")
            .map(|err| err.code.clone());
        let is_settled = |m: &Value| {
            matches!(
                m["agent_status"].as_str(),
                Some("completed" | "failed" | "cancelled" | "stopped" | "aborted")
            )
        };
        let finished_groups = snapshots
            .iter()
            .filter(|group| !group.is_empty() && group.iter().all(|(_, _, _, m)| is_settled(m)))
            .count();
        let any_finished_member = snapshots
            .iter()
            .flat_map(|group| group.iter())
            .any(|(_, _, _, m)| is_settled(m));
        let remaining = deadline.saturating_duration_since(Instant::now());
        if wait_s <= 0.0
            || remaining.is_zero()
            || snapshots.iter().any(Vec::is_empty)
            || finished_groups == requested_ids.len()
            || (!wait_all && any_finished_member)
        {
            break (snapshots, false, false, false, swarm_error);
        }

        // Check active local ownership for pending members and bind event wakeups.
        let mut pending_by_swarm: std::collections::HashMap<(String, String), Vec<&str>> =
            std::collections::HashMap::new();
        for group in &snapshots {
            for (key, run_id, agent_id, val) in group {
                if !is_settled(val) && !key.is_empty() {
                    pending_by_swarm
                        .entry((key.clone(), run_id.clone()))
                        .or_default()
                        .push(agent_id.as_str());
                }
            }
        }
        #[cfg(target_os = "linux")]
        let mut newly_bound = false;
        let mut missing_owner = false;
        for ((key, run_id), members) in &pending_by_swarm {
            let has_owner = port.live_swarm_sessions().is_some_and(|sessions| {
                sessions.observes_native_members(port.owner_user_id, key, run_id, members)
            });
            if !has_owner {
                missing_owner = true;
            }
            #[cfg(target_os = "linux")]
            if let Some(ref waiter) = subscription {
                if bound_keys.insert((key.clone(), run_id.clone())) {
                    waiter.bind_swarm(key, run_id);
                    newly_bound = true;
                }
            }
        }
        if missing_owner {
            if !rechecked_after_owner_exit {
                rechecked_after_owner_exit = true;
                continue;
            }
            break (snapshots, false, true, false, swarm_error);
        }
        #[cfg(target_os = "linux")]
        if newly_bound {
            continue;
        }
        if port.registry.as_ref().is_some_and(|reg| reg.is_quiescing()) {
            break (snapshots, false, false, true, swarm_error);
        }
        if port.registry.as_ref().is_some_and(|reg| {
            reg.has_pending_steer(port.owner_user_id, &port.task_id, conversation)
        }) {
            break (snapshots, true, false, false, swarm_error);
        }
        let wait_dur = deadline.saturating_duration_since(Instant::now());
        #[cfg(target_os = "linux")]
        if let Some(ref waiter) = subscription {
            waiter.wait(wait_dur);
        } else {
            thread::sleep(wait_dur.min(Duration::from_millis(100)));
        }
        #[cfg(not(target_os = "linux"))]
        thread::sleep(wait_dur.min(Duration::from_millis(100)));
    };
    if cancel_precedes_quiesce(
        cancel,
        quiesced || port.registry.as_ref().is_some_and(|reg| reg.is_quiescing()),
    ) {
        return ToolRun::Cancelled { entered: true };
    }
    let mut sections = Vec::new();
    let mut unavailable = Vec::new();
    for (id, group) in requested_ids.iter().zip(&snapshots) {
        if group.is_empty() {
            unavailable.push(id.as_str());
        } else if group.len() == 1 && group[0].2 == *id {
            sections.push(format!("== {id} (swarm agent) ==\n{}", group[0].3));
        } else {
            for (_, run_id, agent_id, member) in group {
                sections.push(format!(
                    "== {agent_id} (swarm agent, run {run_id}) ==\n{member}"
                ));
            }
        }
    }
    let is_error = sections.is_empty();
    if !unavailable.is_empty() {
        if let Some(code) = swarm_error {
            sections.push(format!("Swarm status unavailable ({code})."));
        }
        sections.push(format!(
            "Swarm handle(s) unavailable in this conversation: {}.",
            unavailable.join(", ")
        ));
    } else if owner_missing {
        sections.push("No completion watch is available for the pending Swarm members. Their current snapshots are shown above.".into());
    } else if quiesced {
        sections.push("The wait ended because the host is quiescing for a planned restart (interrupted_by_quiesce). Pending work continues.".into());
    } else if pending_input {
        sections.push("The wait ended because new input is ready for this conversation.".into());
    } else if wait_s > 0.0
        && Instant::now() >= deadline
        && snapshots.iter().flat_map(|g| g.iter()).any(|(_, _, _, m)| {
            !matches!(
                m["agent_status"].as_str(),
                Some("completed" | "failed" | "cancelled" | "stopped" | "aborted")
            )
        })
    {
        sections.push("The wait limit was reached. Pending work continues.".into());
    }
    ToolRun::Finished {
        output: sections.join("\n\n"),
        is_error,
    }
}

#[cfg(target_os = "linux")]
enum PolledHandle {
    Command(
        Value,
        Option<super::command_background_wake::BackgroundReceipt>,
    ),
    Swarm(Value),
    SwarmRun(Vec<(String, String, String, Value)>),
}

#[cfg(target_os = "linux")]
impl PolledHandle {
    fn is_member_settled(info: &Value) -> bool {
        matches!(
            info["agent_status"].as_str(),
            Some("completed" | "failed" | "cancelled" | "stopped" | "aborted")
        )
    }

    fn finished(&self) -> bool {
        match self {
            Self::Command(info, _) => info["status"] == "completed",
            Self::Swarm(info) => Self::is_member_settled(info),
            Self::SwarmRun(members) => {
                !members.is_empty()
                    && members
                        .iter()
                        .all(|(_, _, _, m)| Self::is_member_settled(m))
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn poll_owned(
    port: &ProductionToolPort,
    call_id: &str,
    delivery: &Delivery,
    name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    use crate::engine::resident::BackgroundCommandScope;
    use tofu_tasks::background;

    let storage = &delivery.storage;
    let conversation = &delivery.conversation;
    let scope = BackgroundCommandScope::from_storage(storage).expect("admitted background storage");
    let registry = port
        .registry
        .as_ref()
        .expect("admitted background registry");
    let legacy = name == "check_background_command";
    let ids = if legacy {
        let Some(id) = args["command_id"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return ToolRun::RefusedBeforeEntry {
                reason: "command_id is required.".into(),
            };
        };
        vec![id.to_owned()]
    } else {
        background::normalize_poll_ids(args)
    };
    let requested_run = args["swarm_run_id"]
        .as_str()
        .map(str::trim)
        .filter(|run| !run.is_empty());
    let read_swarms = || {
        super::swarm_current::read_matching_swarms(
            &super::storage_tools::StorageToolContext {
                client: storage,
                owner_user_id: port.owner_user_id,
                conversation_id: conversation,
                task_id: &port.task_id,
                turn_id: &port.task_id,
                call_id: "",
                frame_id: 0,
                pending_subframe_folds: None,
            },
            requested_run,
            port.live_swarm_sessions(),
        )
    };
    if ids.is_empty() {
        let active =
            registry.background_commands_in_conversation(port.owner_user_id, conversation, scope);
        let swarm_agents = read_swarms().map(|list| {
            list.into_iter()
                .flat_map(|s| s.agents())
                .collect::<Vec<_>>()
        });
        let mut output = background::format_poll_dashboard(
            &active.into_values().collect::<Vec<_>>(),
            swarm_agents.as_deref().unwrap_or(&[]),
            &[],
        );
        if let Err(error) = swarm_agents {
            if error.code != "database_unsupported" {
                output.push_str(&format!("\nSwarm status unavailable ({}).", error.code));
            }
        }
        return ToolRun::Finished {
            output,
            is_error: false,
        };
    }

    let wait_s = background::coerce_wait_s(args, BACKGROUND_POLL_WAIT_CAP_S as f64);
    let deadline = Instant::now() + std::time::Duration::from_secs_f64(wait_s);
    let wait_all = args["mode"] == "all";
    let mut bound_runs: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    let mut rechecked_after_owner_exit = false;
    let mut durable_swarm_watch: Option<super::command_background_wait::DurableSwarmWatch> = None;
    // Register before reading the first command snapshot. The exact Swarm
    // runs are bound after their durable resolution, then sampled again.
    let subscription = (wait_s > 0.0).then(|| {
        registry.background_poll_events.subscribe(
            port.owner_user_id,
            conversation,
            scope,
            &port.task_id,
        )
    });
    let _cancel_wake = subscription
        .as_ref()
        .map(|waiter| cancel.on_cancel(waiter.cancel_waker()));
    let (snapshots, pending_input, swarm_owner_missing, quiesced, swarm_error) = loop {
        if cancel_precedes_quiesce(cancel, registry.is_quiescing()) {
            return ToolRun::Cancelled { entered: true };
        }
        let active =
            registry.background_commands_in_conversation(port.owner_user_id, conversation, scope);
        let selected = ids
            .iter()
            .filter(|id| {
                !active
                    .get(id.as_str())
                    .is_some_and(|state| state["status"] == "running")
            })
            .map(|id| format!("background:{id}"))
            .collect();
        let completed =
            match super::command_background_wake::background_rows(storage, conversation, &selected)
            {
                Ok(rows) => rows,
                Err(error) => {
                    return ToolRun::Finished {
                        output: format!("Background command results unavailable ({}).", error.code),
                        is_error: true,
                    }
                }
            };
        let mut snapshots: Vec<_> = ids
            .iter()
            .map(|id| {
                let key = format!("background:{id}");
                let durable = completed.get(&key).and_then(|row| {
                    let receipt = super::command_background_wake::receipt_from_row(&key, row)?;
                    let result = background::background_completion_body(id, &receipt.text)
                        .unwrap_or(&receipt.text);
                    Some((
                        json!({"command_id": id, "status":"completed", "elapsed_s":Value::Null, "result":result}),
                        Some(receipt),
                    ))
                });
                durable
                    .or_else(|| active.get(id).cloned().map(|info| (info, None)))
                    .map(|(info, receipt)| PolledHandle::Command(info, receipt))
            })
            .collect();

        let swarms = if !legacy && snapshots.iter().any(Option::is_none) {
            read_swarms()
        } else {
            Ok(Vec::new())
        };
        let mut member_sources: Vec<Option<(String, String)>> = vec![None; ids.len()];
        if !legacy && snapshots.iter().any(Option::is_none) {
            let sctx = super::storage_tools::StorageToolContext {
                client: storage,
                owner_user_id: port.owner_user_id,
                conversation_id: conversation,
                task_id: &port.task_id,
                turn_id: &port.task_id,
                call_id: "",
                frame_id: 0,
                pending_subframe_folds: None,
            };
            let swarm_slice = swarms.as_deref().ok();
            for ((id, info), src) in ids.iter().zip(&mut snapshots).zip(&mut member_sources) {
                if info.is_none() {
                    let matches =
                        resolve_swarm_poll_matches(&sctx, swarm_slice, requested_run, id, cancel);
                    if matches.len() == 1 && matches[0].2 == *id {
                        if let Some((key, run_id, _, member)) = matches.into_iter().next() {
                            if !key.is_empty() {
                                *src = Some((key, run_id));
                            }
                            *info = Some(PolledHandle::Swarm(member));
                        }
                    } else if !matches.is_empty() {
                        *info = Some(PolledHandle::SwarmRun(matches));
                    }
                }
            }
        }
        let swarm_error = swarms
            .as_ref()
            .err()
            .filter(|error| error.code != "database_unsupported")
            .map(|error| error.code.clone());
        let Some(waiter) = &subscription else {
            break (snapshots, false, false, false, swarm_error);
        };

        let finished = snapshots
            .iter()
            .flatten()
            .filter(|info| info.finished())
            .count();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero()
            || snapshots.iter().any(Option::is_none)
            || finished == ids.len()
            || (!wait_all && finished > 0)
        {
            break (snapshots, false, false, false, swarm_error);
        }
        let mut pending_by_swarm: std::collections::HashMap<(String, String), Vec<&str>> =
            std::collections::HashMap::new();
        for ((id, info), src) in ids.iter().zip(&snapshots).zip(&member_sources) {
            match (info, src) {
                (Some(info @ PolledHandle::Swarm(_)), Some((key, run_id))) => {
                    if !info.finished() {
                        pending_by_swarm
                            .entry((key.clone(), run_id.clone()))
                            .or_default()
                            .push(id.as_str());
                    }
                }
                (Some(PolledHandle::SwarmRun(members)), _) => {
                    for (key, run_id, agent_id, member) in members {
                        if !PolledHandle::is_member_settled(member) && !key.is_empty() {
                            pending_by_swarm
                                .entry((key.clone(), run_id.clone()))
                                .or_default()
                                .push(agent_id.as_str());
                        }
                    }
                }
                _ => {}
            }
        }
        if !pending_by_swarm.is_empty() {
            let mut newly_bound = false;
            let mut owner_missing = false;
            for ((key, run_id), pending_members) in &pending_by_swarm {
                let has_owner = port.swarm_sessions.as_ref().is_some_and(|sessions| {
                    sessions.observes_native_members(
                        port.owner_user_id,
                        key,
                        run_id,
                        pending_members,
                    )
                });
                if !has_owner
                    && durable_swarm_watch
                        .as_ref()
                        .is_none_or(|watch| watch.failed())
                {
                    if !rechecked_after_owner_exit {
                        rechecked_after_owner_exit = true;
                        newly_bound = true;
                        break;
                    }
                    if durable_swarm_watch.is_none()
                        && tofu_contracts::swarm_native_dispatch::native_run_digest(run_id)
                            .is_some()
                    {
                        durable_swarm_watch =
                            super::command_background_wait::DurableSwarmWatch::attach(
                                Arc::clone(storage),
                                conversation,
                                run_id,
                                deadline,
                                cancel,
                                waiter,
                            );
                        if durable_swarm_watch.is_some() {
                            waiter.bind_swarm(key, run_id);
                            bound_runs.insert((key.clone(), run_id.clone()));
                            newly_bound = true;
                            break;
                        }
                    }
                    owner_missing = true;
                    break;
                }
                if bound_runs.insert((key.clone(), run_id.clone())) {
                    waiter.bind_swarm(key, run_id);
                    newly_bound = true;
                }
            }
            if owner_missing {
                break (snapshots, false, true, false, swarm_error);
            }
            if newly_bound {
                continue;
            }
        }
        if registry.is_quiescing() {
            break (snapshots, false, false, true, swarm_error);
        }
        let foreign_result_ids = waiter
            .take_changed()
            .into_iter()
            .filter(|id| !ids.contains(id))
            .map(|id| format!("background:{id}"))
            .collect();
        let other_receipt = super::command_background_wake::background_rows(
            storage,
            conversation,
            &foreign_result_ids,
        )
        .is_ok_and(|rows| !rows.is_empty());
        if other_receipt
            || registry.has_pending_steer(port.owner_user_id, &port.task_id, conversation)
        {
            break (snapshots, true, false, false, swarm_error);
        }
        waiter.wait(deadline.saturating_duration_since(Instant::now()));
    };
    if cancel_precedes_quiesce(
        cancel,
        quiesced || port.registry.as_ref().is_some_and(|reg| reg.is_quiescing()),
    ) {
        return ToolRun::Cancelled { entered: true };
    }

    let mut sections = Vec::new();
    let mut unavailable = Vec::new();
    for (id, info) in ids.iter().zip(&snapshots) {
        let text = match info {
            Some(PolledHandle::Swarm(member)) => format!("== {id} (swarm agent) ==\n{member}"),
            Some(PolledHandle::SwarmRun(members)) => members
                .iter()
                .map(|(_, run_id, agent_id, member)| {
                    format!("== {agent_id} (swarm agent, run {run_id}) ==\n{member}")
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
            Some(PolledHandle::Command(info, _)) if info["status"] == "publishing" => {
                format!("{id}: the command exited and its result is being saved.")
            }
            Some(PolledHandle::Command(info, _)) if legacy => {
                background::format_check_background_result(id, info, &[], 0.0, 0.0, "")
                    ["tool_content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            }
            Some(PolledHandle::Command(info, _)) => {
                background::format_poll_command_section(info, false, None, None)
            }
            None => {
                unavailable.push(id.as_str());
                continue;
            }
        };
        sections.push(text);
    }
    let is_error = sections.is_empty();
    if !unavailable.is_empty() {
        if let Some(code) = swarm_error {
            sections.push(format!("Swarm status unavailable ({code})."));
        }
        sections.push(format!(
            "Background handle(s) unavailable in this conversation: {}.",
            unavailable.join(", ")
        ));
    } else if swarm_owner_missing {
        sections.push("No completion watch is available for the pending Swarm members. Their current snapshots are shown above.".into());
    } else if quiesced {
        sections.push("The wait ended because the host is quiescing for a planned restart (interrupted_by_quiesce). Pending work continues.".into());
    } else if pending_input {
        sections.push("The wait ended because new input is ready for this conversation.".into());
    } else if wait_s > 0.0
        && Instant::now() >= deadline
        && snapshots.iter().flatten().any(|info| !info.finished())
    {
        sections.push("The wait limit was reached. Pending work continues.".into());
    }
    let output = sections.join("\n\n");
    if !is_error && !call_id.is_empty() {
        let polled_receipts: Vec<_> = snapshots
            .into_iter()
            .filter_map(|info| match info {
                Some(PolledHandle::Command(_, Some(receipt))) => Some(receipt),
                _ => None,
            })
            .collect();
        if !polled_receipts.is_empty() {
            port.record_polled_background_receipts(call_id, polled_receipts);
        }
    }
    ToolRun::Finished { output, is_error }
}

pub(super) fn kill(port: &ProductionToolPort, args: &Value, cancel: &CancelToken) -> ToolRun {
    #[cfg(target_os = "linux")]
    if port.command_stop_allowed && !port.conversation_id.is_empty() && !cancel.is_cancelled() {
        if let (Some(root), Some(storage), Some(registry)) = (
            &port.command_background_root,
            &port.storage_client,
            &port.registry,
        ) {
            if storage.owner_id() == port.owner_user_id
                && registry.owns_active_conversation(
                    port.owner_user_id,
                    &port.task_id,
                    &port.conversation_id,
                )
            {
                return kill_owned(port, args, root, storage, registry);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (port, args, cancel);
    ToolRun::RefusedBeforeEntry {
        reason: "Background command stop requires the owning saved conversation.".into(),
    }
}

#[cfg(target_os = "linux")]
fn kill_owned(
    port: &ProductionToolPort,
    args: &Value,
    root: &std::path::Path,
    storage: &StorageV2Client,
    registry: &crate::engine::resident::ActiveTurnRegistry,
) -> ToolRun {
    let list = args["ids"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let single = args["id"].as_str().or_else(|| args["command_id"].as_str());
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<_> = single
        .into_iter()
        .chain(list.iter().filter_map(Value::as_str))
        .map(str::trim)
        .filter(|id| !id.is_empty() && seen.insert(*id))
        .collect();
    if ids.is_empty() || list.iter().any(|value| !value.is_string()) {
        return ToolRun::RefusedBeforeEntry {
            reason: "A background command handle is required.".into(),
        };
    }
    use crate::engine::resident::{BackgroundCommandScope, BackgroundStopTarget};
    let Some(scope) = BackgroundCommandScope::from_storage(storage) else {
        return ToolRun::RefusedBeforeEntry {
            reason: "A background command is unavailable in this conversation.".into(),
        };
    };
    let targets: Option<Vec<_>> = ids
        .into_iter()
        .map(|id| {
            registry
                .owned_background_stop(port.owner_user_id, &port.conversation_id, id, scope)
                .map(|target| (id, target))
        })
        .collect();
    let Some(targets) = targets else {
        return ToolRun::RefusedBeforeEntry {
            reason: "A background command is unavailable in this conversation.".into(),
        };
    };
    let mut results = Vec::new();
    let mut accepted = false;
    for (id, target) in targets {
        let signalled = match target {
            BackgroundStopTarget::Recorded(identity) => {
                super::command_background_records::request_stop(
                    root,
                    storage,
                    &port.conversation_id,
                    id,
                    &identity,
                )
                .unwrap_or(false)
            }
            BackgroundStopTarget::Handoff(handoff) => handoff.request(),
        };
        accepted |= signalled;
        let outcome = tofu_tasks::background::format_kill_handle_outcome(
            id, "command", "running", signalled, false,
        );
        results.push(outcome["line"].as_str().unwrap_or_default().to_owned());
    }
    ToolRun::Finished {
        output: results.join("\n"),
        is_error: !accepted,
    }
}

#[derive(Clone)]
pub(in crate::engine) struct Delivery {
    storage: Arc<StorageV2Client>,
    conversation: String,
    #[cfg(target_os = "linux")]
    data_root: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    wake: Option<(String, Arc<std::sync::atomic::AtomicBool>)>,
    #[cfg(target_os = "linux")]
    poll_events: Arc<super::command_background_wait::BackgroundPollEvents>,
}

impl Delivery {
    pub(super) fn admit(port: &ProductionToolPort, cancel: &CancelToken) -> Result<Self, ToolRun> {
        if cancel.is_cancelled() {
            return Err(ToolRun::Cancelled { entered: false });
        }
        let delivery = Self::owned(port)?;
        let scope = json!({"conv_id":delivery.conversation,"user_id":delivery.storage.owner_id(),"derive_messages":false});
        let saved = delivery
            .storage
            .query_with_wait("conversation.get", scope.as_object(), None, None, false)
            .map_err(|_| ToolRun::RefusedBeforeEntry {
                reason: "The saved conversation for background command completion is unavailable."
                    .into(),
            })?;
        if !saved.is_object() {
            return Err(missing_destination());
        }
        if cancel.is_cancelled() {
            return Err(ToolRun::Cancelled { entered: false });
        }
        Ok(delivery)
    }

    pub(super) fn owned(port: &ProductionToolPort) -> Result<Self, ToolRun> {
        if port.command_background_root.is_none()
            || port.conversation_id.is_empty()
            || !port.registry.as_ref().is_some_and(|registry| {
                registry.owns_active_conversation(
                    port.owner_user_id,
                    &port.task_id,
                    &port.conversation_id,
                )
            })
        {
            return Err(missing_destination());
        }
        let Some(storage) = port.storage_client.as_ref().filter(|client| {
            cfg!(unix)
                && matches!(
                    client.backend(),
                    StorageBackend::TofuDb | StorageBackend::Sqlite
                )
                && client.owner_id() == port.owner_user_id
        }) else {
            return Err(ToolRun::RefusedBeforeEntry {
                reason: "The selected storage or runtime cannot publish background command completion. Run this command in the foreground.".into(),
            });
        };
        Ok(Self {
            storage: Arc::clone(storage),
            conversation: port.conversation_id.clone(),
            #[cfg(target_os = "linux")]
            data_root: port
                .command_background_root
                .as_ref()
                .expect("admitted root")
                .clone(),
            #[cfg(target_os = "linux")]
            wake: port.command_background_wake.clone(),
            #[cfg(target_os = "linux")]
            poll_events: Arc::clone(
                &port
                    .registry
                    .as_ref()
                    .expect("admitted registry")
                    .background_poll_events,
            ),
        })
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn prepare_handoff(
        self,
        command: &str,
        pid: u32,
        deadline: Option<Instant>,
    ) -> std::io::Result<Completion> {
        let command_id = format!("bg_{}", crate::round::random_hex(6));
        let mut record = Record::create(
            &self.data_root,
            &self.storage,
            &self.conversation,
            &command_id,
            command,
            self.wake.as_ref().map(|(attempt, _)| attempt.as_str()),
        )?;
        record.prepare_handoff(pid)?;
        Ok(Completion {
            delivery: self,
            command_id,
            deadline,
            record,
        })
    }

    #[cfg(target_os = "linux")]
    fn drive_wakes(&self) {
        if let Some((_, shutdown)) = &self.wake {
            super::command_background_records::drive_wakes(
                &self.data_root,
                &self.storage,
                shutdown,
                Some(&self.conversation),
            );
        }
    }

    pub(super) fn prepare(self, command: &str) -> std::io::Result<Prepared> {
        let command_id = format!("bg_{}", crate::round::random_hex(6));
        #[cfg(target_os = "linux")]
        let (record, shell) = {
            let record = Record::create(
                &self.data_root,
                &self.storage,
                &self.conversation,
                &command_id,
                command,
                self.wake
                    .as_ref()
                    .map(|(attempt_id, _)| attempt_id.as_str()),
            )?;
            let shell = record.shell()?;
            (record, shell)
        };
        #[cfg(not(target_os = "linux"))]
        let shell = command.to_owned();
        Ok(Prepared {
            delivery: self,
            command_id,
            shell,
            #[cfg(target_os = "linux")]
            record,
        })
    }
}

pub(super) struct Prepared {
    delivery: Delivery,
    command_id: String,
    shell: String,
    #[cfg(target_os = "linux")]
    record: Record,
}

impl Prepared {
    pub(super) fn shell(&self) -> &str {
        &self.shell
    }

    pub(super) fn uses_launch_gate(&self) -> bool {
        cfg!(target_os = "linux")
    }

    #[cfg(target_os = "linux")]
    pub(super) fn record_dir(&self) -> &std::path::Path {
        self.record.dir()
    }

    fn release(self, child: &mut Child, spec: &CommandSpec) -> std::io::Result<Completion> {
        #[cfg(target_os = "linux")]
        let record = {
            use std::io::Write;
            let mut gate = child.stdin.take().ok_or_else(|| {
                std::io::Error::other("background command launch gate is unavailable")
            })?;
            let mut record = self.record;
            record.arm(child.id())?;
            if let Err(error) = gate.write_all(b"start\n") {
                record.discard();
                return Err(error);
            }
            record
        };
        #[cfg(not(target_os = "linux"))]
        let _ = child;
        Ok(Completion {
            delivery: self.delivery,
            command_id: self.command_id,
            #[cfg(not(target_os = "linux"))]
            command: spec.command.clone(),
            deadline: spec
                .timeout
                .and_then(|timeout| Instant::now().checked_add(timeout)),
            #[cfg(target_os = "linux")]
            record,
        })
    }

    pub(super) fn track(
        self,
        spec: &CommandSpec,
        cancel: &CancelToken,
        child: Child,
        stdout: Option<JoinHandle<String>>,
        stderr: Option<JoinHandle<String>>,
        services: Option<CommandServiceLease>,
    ) -> CommandOutcome {
        let pid = child.id();
        let command_id = self.command_id.clone();
        let conversation = self.delivery.conversation.clone();
        let mut child = Some(child);
        let mut launch_error = None;
        let accepted = !cancel.is_cancelled()
            && spec.registry.as_ref().is_some_and(|registry| {
                registry.register_direct_background_command(
                    spec.owner_user_id,
                    &spec.task_id,
                    &conversation,
                    || {
                        let completion =
                            match self.release(child.as_mut().expect("untracked child"), spec) {
                                Ok(completion) => completion,
                                Err(error) => {
                                    launch_error = Some(error);
                                    return None;
                                }
                            };
                        Some(BackgroundCommandHandle::spawn_tracker_with_completion(
                            spec.owner_user_id,
                            spec.task_id.clone(),
                            conversation.clone(),
                            command_id.clone(),
                            spec.command.clone(),
                            pid,
                            child.take().expect("untracked child"),
                            stdout,
                            stderr,
                            services,
                            Some(completion),
                            None,
                        ))
                    },
                )
            });
        if let Some(mut child) = child {
            let _ = terminate(&mut child);
        }
        CommandOutcome {
            exit_code: None,
            signal: None,
            timed_out: false,
            cancelled: !accepted && launch_error.is_none(),
            interrupted: false,
            backgrounded: accepted,
            background_command_id: accepted.then_some(command_id),
            error_kind: (!accepted).then(|| {
                if launch_error.is_some() {
                    "background_launch_failed".into()
                } else {
                    "cancelled".into()
                }
            }),
            stdout: String::new(),
            stderr: launch_error
                .map(|error| format!("Error starting durable background command: {error}"))
                .unwrap_or_default(),
            pid: Some(pid),
        }
    }
}

pub(in crate::engine) struct Completion {
    delivery: Delivery,
    command_id: String,
    #[cfg(not(target_os = "linux"))]
    command: String,
    deadline: Option<Instant>,
    #[cfg(target_os = "linux")]
    record: Record,
}

impl Completion {
    pub(in crate::engine) fn command_id(&self) -> &str {
        &self.command_id
    }

    pub(in crate::engine) fn accept_handoff(&mut self) {
        #[cfg(target_os = "linux")]
        self.record.accept_handoff();
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn captures_handoff(&self) -> bool {
        self.record.captures_handoff()
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn poll_notifier(&self) -> impl FnOnce() + Send + 'static {
        let events = Arc::clone(&self.delivery.poll_events);
        let owner = self.delivery.storage.owner_id();
        let scope = self.storage_scope();
        let conversation = self.delivery.conversation.clone();
        let command = self.command_id.clone();
        move || {
            if let Some(scope) = scope {
                events.command_settled(owner, &conversation, scope, &command);
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn storage_scope(
        &self,
    ) -> Option<crate::engine::resident::BackgroundCommandScope> {
        crate::engine::resident::BackgroundCommandScope::from_storage(&self.delivery.storage)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn supervisor_identity(&self) -> Option<Value> {
        (!self.record.captures_handoff()).then(|| self.record.supervisor_identity().clone())
    }

    pub(in crate::engine) fn started_at_ms(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            Some(self.record.started_at_ms())
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    pub(in crate::engine) fn exit_code(&self, status: Option<ExitStatus>) -> Option<i32> {
        #[cfg(target_os = "linux")]
        {
            if self.record.captures_handoff() {
                return status.and_then(|status| status.code());
            }
            self.record.logged_exit()
        }
        #[cfg(not(target_os = "linux"))]
        {
            status.and_then(|status| status.code())
        }
    }

    pub(in crate::engine) fn wait_for_exit(&self, mut child: Child) -> (Option<ExitStatus>, bool) {
        let Some(deadline) = self.deadline else {
            return (child.wait().ok(), false);
        };
        if let Ok(Some(status)) = child.try_wait() {
            return (Some(status), false);
        }
        #[cfg(unix)]
        {
            let pgid = child.id() as libc::pid_t;
            let exit_signal = Arc::new((
                Mutex::new(None::<std::io::Result<ExitStatus>>),
                Condvar::new(),
            ));
            let waiter_signal = Arc::clone(&exit_signal);
            let waiter = thread::spawn(move || {
                let res = child.wait();
                let (lock, cv) = &*waiter_signal;
                let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                *slot = Some(res);
                cv.notify_all();
            });
            let (lock, cv) = &*exit_signal;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (mut guard, _) = wait_slot_until(cv, guard, deadline);
            if let Some(res) = guard.take() {
                drop(guard);
                let _ = waiter.join();
                return (res.ok(), false);
            }
            // Deadline reached while child remains unreaped inside `waiter` (reserving its pgid):
            // signal SIGTERM, wait event-driven up to REAP_GRACE_MS, then SIGKILL.
            let reap_grace = Duration::from_millis(super::command::REAP_GRACE_MS);
            super::command::signal_process_group(pgid, libc::SIGTERM);
            let (guard, exited_on_term) = wait_slot_until(cv, guard, Instant::now() + reap_grace);
            if !exited_on_term {
                super::command::signal_process_group(pgid, libc::SIGKILL);
            }
            let status = finish_exit_waiter(pgid, &exit_signal, guard, waiter, reap_grace);
            (status, true)
        }
        #[cfg(not(unix))]
        {
            let poll = Duration::from_millis(super::command::COMMAND_POLL_MS);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return (Some(status), false),
                    Ok(None) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            let _ = child.kill();
                            return (
                                wait_child_for_reap_grace(&mut child, "command_background")
                                    .ok()
                                    .flatten(),
                                true,
                            );
                        }
                        thread::sleep(remaining.min(poll));
                    }
                    Err(_) => {
                        let _ = child.kill();
                        return (
                            wait_child_for_reap_grace(&mut child, "command_background")
                                .ok()
                                .flatten(),
                            false,
                        );
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn discard_for_conversation_stop(self) {
        self.record.discard();
    }

    #[cfg(not(target_os = "linux"))]
    pub(in crate::engine) fn discard_for_conversation_stop(self) {}

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn publish(
        self,
        status: Option<ExitStatus>,
        timed_out: bool,
        interrupted: bool,
        stdout: String,
        stderr: String,
    ) {
        if self.record.captures_handoff() {
            let Some(status) = status else {
                eprintln!(
                    "background command {} could not establish a subprocess exit",
                    self.command_id
                );
                self.record.discard();
                self.delivery.drive_wakes();
                return;
            };
            use std::os::unix::process::ExitStatusExt;
            let outcome = CommandOutcome {
                exit_code: status.code(),
                signal: status.signal(),
                timed_out,
                cancelled: false,
                interrupted,
                backgrounded: false,
                background_command_id: None,
                error_kind: None,
                stdout,
                stderr,
                pid: None,
            };
            if let Err(error) = self
                .record
                .stage_handoff_result(&self.delivery.storage, &outcome)
            {
                eprintln!(
                    "background command {} completion capture failed ({error})",
                    self.command_id
                );
                match self.record.discard_unstaged_handoff() {
                    Ok(true) => {
                        self.delivery.drive_wakes();
                        return;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        eprintln!(
                            "background handoff {} journal cleanup failed ({error})",
                            self.command_id
                        );
                        return;
                    }
                }
            }
        }
        if let Err(error) = self
            .record
            .publish(&self.delivery.storage, status, timed_out)
        {
            eprintln!(
                "background command {} completion publication failed ({error})",
                self.command_id
            );
            return;
        }
        self.delivery.drive_wakes();
    }

    #[cfg(not(target_os = "linux"))]
    pub(in crate::engine) fn publish(
        self,
        status: Option<ExitStatus>,
        timed_out: bool,
        interrupted: bool,
        stdout: String,
        stderr: String,
    ) {
        let Some(status) = status else {
            eprintln!(
                "background command {} could not establish a subprocess exit",
                self.command_id
            );
            return;
        };
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            status.signal()
        };
        #[cfg(not(unix))]
        let signal = None;
        let outcome = CommandOutcome {
            exit_code: status.code(),
            signal,
            timed_out,
            cancelled: false,
            interrupted,
            backgrounded: false,
            background_command_id: None,
            error_kind: None,
            stdout,
            stderr,
            pid: None,
        };
        let payload = receipt_payload(
            self.delivery.storage.owner_id(),
            &self.delivery.conversation,
            &self.command_id,
            &self.command,
            &outcome,
            crate::engine::resident::now_unix_ms(),
        );
        if let Err(error) = publish_receipt(&self.delivery.storage, &payload) {
            eprintln!(
                "background command {} completion publication failed ({})",
                self.command_id, error.code
            );
        }
    }
}

pub(super) fn receipt_payload(
    owner_user_id: u64,
    conversation: &str,
    command_id: &str,
    command: &str,
    outcome: &CommandOutcome,
    timestamp: u64,
) -> Value {
    let mut status_fields = json!({"timedOut":outcome.timed_out});
    if outcome.cancelled || outcome.interrupted {
        status_fields["interrupted"] = json!(true);
    }
    if let Some(code) = outcome.exit_code {
        status_fields["exitCode"] = json!(code);
    }
    let result = outcome.format_tool_output(command);
    let envelope =
        build_background_completion_envelope(command_id, command, &result, &status_fields);
    json!({
        "conv_id": conversation,
        "user_id": owner_user_id,
        "queue_id": format!("background:{command_id}"),
        "kind": "background_receipt",
        "priority": 80,
        "message": {
            "text": envelope["payload"],
            "_backgroundCommand": command_id,
            "_backgroundCommandCompletion": envelope["record"],
            "timestamp": timestamp,
        },
        "config": {},
        "created_at_ms": timestamp,
    })
}

pub(super) fn publish_receipt(
    storage: &StorageV2Client,
    payload: &Value,
) -> tofu_storage_client::StorageResult<Value> {
    storage.command(
        "queue.enqueue",
        payload.as_object(),
        payload["queue_id"].as_str(),
        None,
    )
}

/// Bounded per-stream pipe capture limit reused from `tools::command::MAX_CAPTURE_BYTES`.
pub(in crate::engine) const PIPE_CAPTURE_MAX_BYTES: usize = super::command::MAX_CAPTURE_BYTES;

/// Poll `child.try_wait()` up to `grace` (using `COMMAND_POLL_MS` cadence), logging
/// a warning and returning `Ok(None)` if the child remains unreaped past `grace`.
pub(in crate::engine) fn wait_child_bounded(
    child: &mut Child,
    grace: Duration,
    context: &str,
) -> std::io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + grace;
    let poll = Duration::from_millis(super::command::COMMAND_POLL_MS);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            eprintln!(
                "tofu-core-rs {context}: child pid={} did not exit within {}ms after kill; leaving unreaped",
                child.id(),
                grace.as_millis()
            );
            return Ok(None);
        }
        thread::sleep(remaining.min(poll));
    }
}

/// Bound post-kill `child.try_wait()` reaping by `tools::command::REAP_GRACE_MS`.
pub(in crate::engine) fn wait_child_for_reap_grace(
    child: &mut Child,
    context: &str,
) -> std::io::Result<Option<ExitStatus>> {
    wait_child_bounded(
        child,
        Duration::from_millis(super::command::REAP_GRACE_MS),
        context,
    )
}

/// Wait on `cv` until `*guard` becomes `Some` or `deadline` expires.
pub(in crate::engine) fn wait_slot_until<'a, T>(
    cv: &Condvar,
    mut guard: std::sync::MutexGuard<'a, Option<T>>,
    deadline: Instant,
) -> (std::sync::MutexGuard<'a, Option<T>>, bool) {
    while guard.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return (guard, false);
        }
        let (next, _) = cv
            .wait_timeout(guard, remaining)
            .unwrap_or_else(|e| e.into_inner());
        guard = next;
    }
    (guard, true)
}

/// Read up to `max_bytes` from `reader`, then drain and discard any remaining
/// bytes until EOF so a chatty subprocess cannot deadlock on a full pipe or OOM.
pub(in crate::engine) fn read_pipe_bounded_and_drain<R: std::io::Read>(
    mut reader: R,
    max_bytes: usize,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining > 0 {
                    out.extend_from_slice(&buf[..n.min(remaining)]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

/// Background thread paired with a one-shot completion channel so responsive
/// threads join immediately while wedged threads (e.g. a pipe held open by a
/// detached descendant) can be detached past a reap deadline.
pub(in crate::engine) struct JoinableTask<T> {
    handle: JoinHandle<()>,
    rx: std::sync::mpsc::Receiver<T>,
}

impl<T: Send + 'static> JoinableTask<T> {
    pub(in crate::engine) fn spawn(f: impl FnOnce() -> T + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let value = f();
            let _ = tx.send(value);
        });
        Self { handle, rx }
    }

    /// Wait unconditionally for completion.
    pub(in crate::engine) fn join(self) -> Option<T> {
        let value = self.rx.recv().ok();
        let _ = self.handle.join();
        value
    }

    /// Wait until `deadline` (waking immediately on completion), or log and detach.
    pub(in crate::engine) fn join_until(
        self,
        deadline: Instant,
        context: &str,
        label: &str,
    ) -> Option<T> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let res = if remaining.is_zero() {
            self.rx.try_recv().map_err(|err| match err {
                std::sync::mpsc::TryRecvError::Empty => std::sync::mpsc::RecvTimeoutError::Timeout,
                std::sync::mpsc::TryRecvError::Disconnected => {
                    std::sync::mpsc::RecvTimeoutError::Disconnected
                }
            })
        } else {
            self.rx.recv_timeout(remaining)
        };
        match res {
            Ok(value) => {
                let _ = self.handle.join();
                Some(value)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = self.handle.join();
                None
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                eprintln!(
                    "tofu-core-rs {context}: detached blocked {label} thread after reap grace elapsed"
                );
                drop(self.handle);
                None
            }
        }
    }

    /// Wait for completion while observing `cancel` and an optional `deadline`.
    /// When `cancel` fires, transitions to a bounded `reap_grace` drain before detaching.
    pub(in crate::engine) fn join_with_cancel_or_deadline(
        self,
        deadline: Option<Instant>,
        reap_grace: Duration,
        cancel: &CancelToken,
        context: &str,
        label: &str,
    ) -> Option<T> {
        let poll = Duration::from_millis(super::command::COMMAND_POLL_MS);
        loop {
            if cancel.is_cancelled() {
                return self.join_until(Instant::now() + reap_grace, context, label);
            }
            let step = match deadline {
                Some(at) => {
                    let remaining = at.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return self.join_until(Instant::now(), context, label);
                    }
                    remaining.min(poll)
                }
                None => poll,
            };
            match self.rx.recv_timeout(step) {
                Ok(value) => {
                    let _ = self.handle.join();
                    return Some(value);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = self.handle.join();
                    return None;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

#[cfg(unix)]
fn finish_exit_waiter(
    pgid: libc::pid_t,
    exit_signal: &Arc<(Mutex<Option<std::io::Result<ExitStatus>>>, Condvar)>,
    guard: std::sync::MutexGuard<'_, Option<std::io::Result<ExitStatus>>>,
    waiter: JoinHandle<()>,
    reap_grace: Duration,
) -> Option<ExitStatus> {
    let (_, cv) = &**exit_signal;
    let (mut guard, exited) = wait_slot_until(cv, guard, Instant::now() + reap_grace);
    let res = guard.take();
    drop(guard);
    if exited {
        let _ = waiter.join();
        res.and_then(Result::ok)
    } else {
        eprintln!(
            "tofu-core-rs command_background: child pgid={pgid} did not exit within {}ms after SIGKILL; detaching waiter",
            reap_grace.as_millis()
        );
        drop(waiter);
        None
    }
}

fn terminate(child: &mut Child) -> std::io::Result<ExitStatus> {
    #[cfg(unix)]
    {
        super::command::reap_process_group(child, child.id() as libc::pid_t)
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        match wait_child_for_reap_grace(child, "command_background")? {
            Some(status) => Ok(status),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "child pid={} did not exit within {}ms after kill",
                    child.id(),
                    super::command::REAP_GRACE_MS
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ports::ToolPort;
    use crate::engine::resident::{ActiveTurnRegistration, ActiveTurnRegistry};
    use crate::engine::types::ToolCall;
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static BG_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    #[cfg(target_os = "linux")]
    struct BgTestHarness {
        root: PathBuf,
        workspace: PathBuf,
        data_root: PathBuf,
        lease: Option<std::os::unix::net::UnixStream>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner_id: u64,
    }

    #[cfg(target_os = "linux")]
    const BG_TEST_SECRET: &[u8] = b"command-bg-unit-test-secret-0123456789";

    #[cfg(target_os = "linux")]
    impl BgTestHarness {
        fn start(label: &str, owner_id: u64) -> Self {
            use tofu_db::daemon::{serve_supervised, DaemonConfig};
            use tofu_db::engine::Engine;

            let seq = BG_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("tofu-cmd-bg-{label}-{}-{seq}", std::process::id()));
            let db_dir = root.join("db");
            let workspace = root.join("ws");
            let data_root = root.join("data");
            fs::create_dir_all(&workspace).unwrap();
            fs::create_dir_all(&data_root).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner_id, Some(1), &mut BG_TEST_SECRET.to_vec())
                    .unwrap();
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
                workspace,
                data_root,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
                owner_id,
            }
        }

        fn client_for(&self, owner: u64) -> Arc<StorageV2Client> {
            use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    BG_TEST_SECRET,
                    owner,
                    Some(1),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }

        fn seed_conversation(&self, client: &StorageV2Client, conv_id: &str) {
            client
                .command(
                    "conversation.create",
                    json!({
                        "conv_id": conv_id,
                        "user_id": self.owner_id,
                        "title": "bg test",
                        "created_at": 1_700_000_000_000u64,
                        "settings": {},
                    })
                    .as_object(),
                    Some(&format!("create-{conv_id}")),
                    None,
                )
                .unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for BgTestHarness {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn specifications_permissions_missing_destination_and_receipt_payload_match_contract() {
        let kill_spec = kill_specification();
        assert_eq!(kill_spec["function"]["name"], "kill");
        assert!(kill_spec["function"]["parameters"]["properties"]["id"].is_object());
        assert!(kill_spec["function"]["parameters"]["properties"]["ids"].is_object());

        let poll_spec = poll_specification();
        assert_eq!(poll_spec["function"]["name"], "poll");
        assert_eq!(
            poll_spec["function"]["parameters"]["properties"]["wait_s"]["maximum"],
            json!(BACKGROUND_POLL_WAIT_CAP_S)
        );

        let empty_ctx = Map::new();
        assert_eq!(permits_stop(&empty_ctx), cfg!(target_os = "linux"));
        assert_eq!(permits_poll(&empty_ctx), cfg!(target_os = "linux"));

        let mut disabled_stop = Map::new();
        disabled_stop.insert("disabledTools".into(), json!(["kill"]));
        assert!(!permits_stop(&disabled_stop));
        assert_eq!(permits_poll(&disabled_stop), cfg!(target_os = "linux"));

        let mut disabled_poll = Map::new();
        disabled_poll.insert("disabled_tools".into(), json!(["check_background_command"]));
        assert!(!permits_poll(&disabled_poll));

        let mut non_owner_role = Map::new();
        non_owner_role.insert("sessionRole".into(), json!("task_worker_l2"));
        assert!(!permits_stop(&non_owner_role));
        assert!(!permits_poll(&non_owner_role));

        let ToolRun::RefusedBeforeEntry { reason } = missing_destination() else {
            panic!("missing_destination must refuse before entry");
        };
        assert!(
            reason.contains("no_saved_conversation"),
            "expected no_saved_conversation semantic refusal, got {reason}"
        );
        assert!(
            !reason.trim_start().starts_with('{'),
            "missing_destination should emit semantic text, not raw JSON: {reason}"
        );

        let outcome = CommandOutcome {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
            interrupted: true,
            backgrounded: false,
            background_command_id: None,
            error_kind: None,
            stdout: "done-line\n".into(),
            stderr: String::new(),
            pid: None,
        };
        let payload = receipt_payload(7, "conv-1", "bg_123456", "echo hi", &outcome, 9_999);
        assert_eq!(payload["conv_id"], "conv-1");
        assert_eq!(payload["user_id"], 7);
        assert_eq!(payload["queue_id"], "background:bg_123456");
        assert_eq!(payload["kind"], "background_receipt");
        assert_eq!(payload["message"]["_backgroundCommand"], "bg_123456");
        assert_eq!(
            payload["message"]["_backgroundCommandCompletion"]["interrupted"],
            json!(true)
        );
        assert_eq!(
            payload["message"]["_backgroundCommandCompletion"]["exitCode"],
            json!(0)
        );
    }

    #[cfg(target_os = "linux")]
    fn build_bg_port(
        harness: &BgTestHarness,
        client: Arc<StorageV2Client>,
        registry: Arc<ActiveTurnRegistry>,
        owner_id: u64,
        task_id: &str,
        conv_id: &str,
        shutdown: Arc<AtomicBool>,
    ) -> ProductionToolPort {
        let mut ctx = Map::new();
        ctx.insert("_projectDispatchAdmission".into(), Value::Null);
        ProductionToolPort::new(
            harness.workspace.clone(),
            owner_id,
            task_id,
            Some(registry),
            None,
        )
        .with_storage(client, conv_id)
        .with_owner_command_background(&ctx, &harness.data_root, "att-1", shutdown)
    }

    #[cfg(target_os = "linux")]
    fn reg_turn(
        registry: &Arc<ActiveTurnRegistry>,
        owner: u64,
        task: &str,
        conv: &str,
    ) -> (CancelToken, crate::engine::resident::ActiveTurnGuard) {
        let cancel = CancelToken::new();
        let guard = registry
            .register(ActiveTurnRegistration {
                owner_user_id: owner,
                task_id: task.into(),
                conversation_id: conv.into(),
                turn_id: format!("turn-{task}"),
                attempt_id: format!("att-{task}"),
                status: "running".into(),
                cancel: cancel.clone(),
                pid: None,
            })
            .unwrap();
        (cancel, guard)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn background_launch_poll_completion_and_output_drain_succeed_deterministically() {
        let harness = BgTestHarness::start("complete", 7);
        let client = harness.client_for(7);
        harness.seed_conversation(&client, "conv-bg-1");
        let registry = ActiveTurnRegistry::new();
        let (_cancel, _guard) = reg_turn(&registry, 7, "task-bg-1", "conv-bg-1");
        let shutdown = Arc::new(AtomicBool::new(false));
        let port = build_bg_port(
            &harness,
            Arc::clone(&client),
            Arc::clone(&registry),
            7,
            "task-bg-1",
            "conv-bg-1",
            Arc::clone(&shutdown),
        );

        // Disjoint `data_root` (outside `workspace`) must STILL permit durable background
        // record writes (`stdout.log`/`stderr.log`/`exit_code`) under Landlock while continuing
        // to block writes to sibling files directly under `data_root`!
        let escape_probe = harness.data_root.join("escape_probe.txt");
        let ToolRun::Finished {
            output: launch_out,
            is_error: false,
        } = port.run(
            &ToolCall {
                id: "call-bg-launch".into(),
                name: "run_command".into(),
                arguments: json!({
                    "command": format!(
                        "printf 'BG_OUT_OK\\n'; printf 'BG_ERR_OK\\n' >&2; touch {} 2>/dev/null || printf 'LANDLOCK_HELD\\n'",
                        escape_probe.display()
                    ),
                    "background": true
                })
                .to_string(),
            },
            &CancelToken::new(),
        )
        else {
            panic!("background run_command must finish with handle");
        };
        let bg_id = launch_out
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .find(|tok| tok.starts_with("bg_") && tok.len() >= 9)
            .expect("launch output must include bg_ command id")
            .to_owned();

        // Event-driven `poll(wait_s: BACKGROUND_POLL_WAIT_CAP_S)` wakes immediately on settlement (zero sleeps).
        let ToolRun::Finished {
            output: poll_out,
            is_error: false,
        } = poll(
            &port,
            "call-poll-1",
            "poll",
            &json!({"id": bg_id, "wait_s": BACKGROUND_POLL_WAIT_CAP_S, "mode": "all"}),
            &CancelToken::new(),
        )
        else {
            panic!("poll must finish after background command settles");
        };
        assert!(poll_out.contains("BG_OUT_OK"), "{poll_out}");
        assert!(poll_out.contains("BG_ERR_OK"), "{poll_out}");
        assert!(
            poll_out.contains("completed") || poll_out.contains(&bg_id),
            "{poll_out}"
        );
        if super::super::os_sandbox::PreparedSandbox::prepare(
            &super::super::os_sandbox::SandboxPolicy::for_workspace(
                harness.workspace.clone(),
                Vec::new(),
            ),
        )
        .landlock_fd()
        .is_some()
        {
            assert!(
                !escape_probe.exists(),
                "Landlock must only permit the private per-command record dir, never sibling data_root paths"
            );
            assert!(poll_out.contains("LANDLOCK_HELD"), "{poll_out}");
        }

        // Legacy `check_background_command` reads the same durable completion receipt.
        let ToolRun::Finished {
            output: legacy_out,
            is_error: false,
        } = poll(
            &port,
            "call-poll-legacy",
            "check_background_command",
            &json!({"command_id": bg_id}),
            &CancelToken::new(),
        )
        else {
            panic!("legacy check_background_command must succeed");
        };
        assert!(legacy_out.contains("BG_OUT_OK"), "{legacy_out}");

        registry.shutdown_background_commands();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn background_kill_reaps_process_group_enforces_owner_and_conversation_isolation_and_is_idempotent(
    ) {
        let harness = BgTestHarness::start("kill-iso", 7);
        let client_owner7 = harness.client_for(7);
        harness.seed_conversation(&client_owner7, "conv-a");
        harness.seed_conversation(&client_owner7, "conv-b");

        let registry = ActiveTurnRegistry::new();
        let (_c1, _g1) = reg_turn(&registry, 7, "task-a", "conv-a");
        let (_c2, _g2) = reg_turn(&registry, 7, "task-b", "conv-b");
        let (_c3, _g3) = reg_turn(&registry, 9, "task-foreign", "conv-a");

        let shutdown = Arc::new(AtomicBool::new(false));
        let port_a = build_bg_port(
            &harness,
            Arc::clone(&client_owner7),
            Arc::clone(&registry),
            7,
            "task-a",
            "conv-a",
            Arc::clone(&shutdown),
        );
        let port_other_conv = build_bg_port(
            &harness,
            Arc::clone(&client_owner7),
            Arc::clone(&registry),
            7,
            "task-b",
            "conv-b",
            Arc::clone(&shutdown),
        );
        let port_foreign_owner = build_bg_port(
            &harness,
            harness.client_for(9),
            Arc::clone(&registry),
            9,
            "task-foreign",
            "conv-a",
            Arc::clone(&shutdown),
        );

        // Create a FIFO readiness sentinel so we know deterministically when the child is live.
        let ready_fifo = harness.workspace.join("bg_live.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&ready_fifo)
            .status()
            .unwrap();
        assert!(status.success());

        let reader_fifo = ready_fifo.clone();
        let ready_reader = thread::spawn(move || fs::read_to_string(&reader_fifo).unwrap());

        let ToolRun::Finished {
            output: launch_out,
            is_error: false,
        } = port_a.run(
            &ToolCall {
                id: "call-bg-long".into(),
                name: "run_command".into(),
                arguments: json!({
                    "command": format!(
                        "printf 'started\\n' > {}; exec /bin/sleep 30",
                        ready_fifo.display()
                    ),
                    "background": true
                })
                .to_string(),
            },
            &CancelToken::new(),
        )
        else {
            panic!("expected background launch");
        };
        assert_eq!(ready_reader.join().unwrap().trim(), "started");
        let bg_id = launch_out
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .find(|tok| tok.starts_with("bg_") && tok.len() >= 9)
            .expect("launch output must include bg_ handle")
            .to_owned();

        // Dashboard poll (no ids) lists the running handle in `conv-a`.
        let ToolRun::Finished {
            output: dash_a,
            is_error: false,
        } = poll(
            &port_a,
            "call-dash",
            "poll",
            &json!({}),
            &CancelToken::new(),
        )
        else {
            panic!("dashboard poll must succeed");
        };
        assert!(dash_a.contains(&bg_id), "{dash_a}");

        // Isolation: different conversation (`conv-b`) and different owner (`9`) cannot poll or kill `bg_id`.
        let ToolRun::Finished {
            output: poll_b,
            is_error: true,
        } = poll(
            &port_other_conv,
            "call-poll-b",
            "poll",
            &json!({"id": bg_id}),
            &CancelToken::new(),
        )
        else {
            panic!("other conversation must not see bg_id");
        };
        assert!(
            poll_b.contains("unavailable in this conversation"),
            "{poll_b}"
        );

        let kill_b = kill(&port_other_conv, &json!({"id": bg_id}), &CancelToken::new());
        assert_eq!(
            kill_b,
            ToolRun::RefusedBeforeEntry {
                reason: "A background command is unavailable in this conversation.".into()
            }
        );

        let kill_foreign = kill(
            &port_foreign_owner,
            &json!({"id": bg_id}),
            &CancelToken::new(),
        );
        assert_eq!(
            kill_foreign,
            ToolRun::RefusedBeforeEntry {
                reason: "A background command is unavailable in this conversation.".into()
            }
        );

        // Owner in originating conversation kills `bg_id` cleanly.
        let ToolRun::Finished {
            output: kill_out,
            is_error: false,
        } = kill(&port_a, &json!({"id": bg_id}), &CancelToken::new())
        else {
            panic!("owner kill must succeed");
        };
        assert!(kill_out.contains(&bg_id), "{kill_out}");

        // Event-driven wait observes the killed command settle cleanly.
        let ToolRun::Finished {
            output: after_kill,
            is_error: false,
        } = poll(
            &port_a,
            "call-poll-after-kill",
            "poll",
            &json!({"id": bg_id, "wait_s": BACKGROUND_POLL_WAIT_CAP_S}),
            &CancelToken::new(),
        )
        else {
            panic!("poll after kill must return settled result");
        };
        assert!(
            after_kill.contains("completed") || after_kill.contains(&bg_id),
            "{after_kill}"
        );

        // Second kill on already-reaped handle refuses idempotently (no error crash, no stray signal).
        let second_kill = kill(&port_a, &json!({"id": bg_id}), &CancelToken::new());
        assert_eq!(
            second_kill,
            ToolRun::RefusedBeforeEntry {
                reason: "A background command is unavailable in this conversation.".into()
            }
        );

        // Argument validation and cancellation edge cases.
        let mixed = poll(
            &port_a,
            "call-mixed",
            "poll",
            &json!({"ids": ["review-loop-1", "asgn-2"]}),
            &CancelToken::new(),
        );
        let ToolRun::Finished {
            output: mixed_out,
            is_error: true,
        } = mixed
        else {
            panic!("mixed ids must fail");
        };
        assert!(mixed_out.contains("mixed_poll_ids"), "{mixed_out}");

        let missing_legacy = poll(
            &port_a,
            "call-missing",
            "check_background_command",
            &json!({}),
            &CancelToken::new(),
        );
        assert_eq!(
            missing_legacy,
            ToolRun::RefusedBeforeEntry {
                reason: "command_id is required.".into()
            }
        );

        let bad_kill = kill(&port_a, &json!({"ids": [123]}), &CancelToken::new());
        assert_eq!(
            bad_kill,
            ToolRun::RefusedBeforeEntry {
                reason: "A background command handle is required.".into()
            }
        );

        let cancelled = CancelToken::new();
        cancelled.cancel("user_abort");
        assert_eq!(
            poll(&port_a, "call-cancelled", "poll", &json!({}), &cancelled),
            ToolRun::Cancelled { entered: false }
        );
        assert_eq!(
            kill(&port_a, &json!({"id": bg_id}), &cancelled),
            ToolRun::RefusedBeforeEntry {
                reason: "Background command stop requires the owning saved conversation.".into()
            }
        );

        registry.shutdown_background_commands();
    }

    #[test]
    fn cancel_precedes_quiesce_distinguishes_restart_from_user_abort() {
        let active = CancelToken::new();
        assert!(!cancel_precedes_quiesce(&active, false));
        assert!(!cancel_precedes_quiesce(&active, true));

        let planned = CancelToken::new();
        planned.cancel(crate::engine::abort::PLANNED_RESTART);
        assert!(cancel_precedes_quiesce(&planned, false));
        assert!(!cancel_precedes_quiesce(&planned, true));

        let shutdown = CancelToken::new();
        shutdown.cancel("server_shutdown");
        assert!(cancel_precedes_quiesce(&shutdown, false));
        assert!(!cancel_precedes_quiesce(&shutdown, true));

        let user = CancelToken::new();
        user.cancel("user_abort");
        assert!(cancel_precedes_quiesce(&user, false));
        assert!(cancel_precedes_quiesce(&user, true));
    }

    #[cfg(unix)]
    #[test]
    fn finish_exit_waiter_detaches_unreaped_child_after_reap_grace() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_w = Arc::clone(&gate);
        let waiter = thread::spawn(move || {
            let (lock, cv) = &*gate_w;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*g {
                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        });
        let exit_signal = Arc::new((
            Mutex::new(None::<std::io::Result<ExitStatus>>),
            Condvar::new(),
        ));
        let signal_w = Arc::clone(&exit_signal);
        let (tx, rx) = std::sync::mpsc::channel();
        let t = thread::spawn(move || {
            let (lock, _) = &*signal_w;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let status =
                finish_exit_waiter(999_999, &signal_w, guard, waiter, Duration::from_millis(40));
            let _ = tx.send(status);
        });
        let res = rx.recv_timeout(Duration::from_millis(600));
        {
            let (lock, cv) = &*gate;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            *g = true;
            cv.notify_all();
        }
        match res {
            Ok(status) => {
                let _ = t.join();
                assert_eq!(status, None);
            }
            Err(_) => {
                drop(t);
                panic!("finish_exit_waiter hung past reap grace");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn wait_child_bounded_returns_none_for_unresponsive_child_within_grace() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let start = Instant::now();
        let res = wait_child_bounded(&mut child, Duration::from_millis(30), "test")
            .expect("try_wait succeeded");
        let elapsed = start.elapsed();
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(res, None);
        assert!(
            elapsed < Duration::from_millis(600),
            "wait_child_bounded exceeded grace bound: {elapsed:?}"
        );
    }

    #[test]
    fn read_pipe_bounded_and_drain_caps_and_drains_excess() {
        let payload = vec![b'x'; PIPE_CAPTURE_MAX_BYTES + 12_345];
        let mut cursor = std::io::Cursor::new(payload);
        let captured = read_pipe_bounded_and_drain(&mut cursor, PIPE_CAPTURE_MAX_BYTES);
        assert_eq!(captured.len(), PIPE_CAPTURE_MAX_BYTES);
        assert_eq!(
            cursor.position() as usize,
            PIPE_CAPTURE_MAX_BYTES + 12_345,
            "excess bytes must be drained to EOF"
        );
    }

    #[test]
    fn joinable_task_joins_promptly_and_detaches_on_timeout() {
        let fast = JoinableTask::spawn(|| 42u32);
        assert_eq!(
            fast.join_until(Instant::now() + Duration::from_secs(1), "test", "fast"),
            Some(42)
        );
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_w = Arc::clone(&gate);
        let slow = JoinableTask::spawn(move || {
            let (lock, cv) = &*gate_w;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*g {
                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            7u32
        });
        let start = Instant::now();
        let detached = slow.join_until(Instant::now() + Duration::from_millis(30), "test", "slow");
        let elapsed = start.elapsed();
        {
            let (lock, cv) = &*gate;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            *g = true;
            cv.notify_all();
        }
        assert_eq!(detached, None);
        assert!(
            elapsed < Duration::from_millis(600),
            "join_until exceeded deadline: {elapsed:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn poll_swarm_matches_run_id_agent_id_and_archive_without_explicit_run_id() {
        let harness = BgTestHarness::start("swarm-poll-lookup", 1);
        let client = harness.client_for(1);
        let conv_id = "conv-swarm-poll-1";
        let swarm_key = format!("swarm:1:{conv_id}");
        let live_run = "run-live-alpha";

        // 1. Seed a live Swarm session with 2 agents (`a1`, `a2`).
        client
            .command(
                "swarm.session.save",
                json!({
                    "swarm_key": swarm_key,
                    "conv_id": conv_id,
                    "task_id": live_run,
                    "status": "running",
                    "specs": [
                        {"id": "a1", "role": "researcher", "objective": "inspect A"},
                        {"id": "a2", "role": "reviewer", "objective": "inspect B"},
                    ],
                    "config": {"user_id": 1},
                    "now_ms": 1000,
                })
                .as_object(),
                Some("seed-swarm-session"),
                None,
            )
            .unwrap();
        for (aid, status, answer) in [("a1", "completed", "finding-alpha"), ("a2", "running", "")] {
            client
                .command(
                    "swarm.agent.save",
                    json!({
                        "swarm_key": swarm_key,
                        "agent_id": aid,
                        "role": "researcher",
                        "objective": "inspect",
                        "status": status,
                        "rounds_used": 1,
                        "messages": [],
                        "result": {"status": status, "final_answer": answer},
                        "delivered": false,
                        "now_ms": 1001,
                    })
                    .as_object(),
                    Some(&format!("seed-agent-{aid}")),
                    None,
                )
                .unwrap();
        }

        // 2. Seed an archived Swarm run (`run-archived-beta`, agents `arch-1`, `arch-2`)
        //    ONLY in `swarm.run_results.v1` (no live session header for this run).
        let archived_run = "run-archived-beta";
        for (aid, ans) in [("arch-1", "archived-one"), ("arch-2", "archived-two")] {
            let key = tofu_storage_client::swarm_archive::key(1, archived_run, aid);
            client
                .command(
                    "record.put",
                    json!({
                        "namespace": tofu_storage_client::swarm_archive::NAMESPACE,
                        "key": key,
                        "user_id": 1,
                        "value": {
                            "format": tofu_storage_client::swarm_archive::FORMAT,
                            "ownerId": 1,
                            "tenantId": 1,
                            "swarmRunId": archived_run,
                            "swarmKey": format!("swarm:1:{conv_id}:old"),
                            "conversationId": conv_id,
                            "agentId": aid,
                            "role": "researcher",
                            "objective": "archived work",
                            "status": "completed",
                            "result": {"status": "completed", "final_answer": ans},
                            "recordedAtMs": 2000,
                        },
                    })
                    .as_object(),
                    Some(&format!("seed-archive-{aid}")),
                    None,
                )
                .unwrap();
        }

        let port = ProductionToolPort::new(harness.workspace.clone(), 1, "task-poll", None, None)
            .with_session_role(crate::engine::tools::SessionRole::ProjectCoordinatorL1)
            .with_storage(Arc::clone(&client), conv_id);
        let cancel = CancelToken::new();

        // Poll by live `run_id` returns BOTH members (`a1` and `a2`).
        let by_live_run = poll(
            &port,
            "call-swarm-run",
            "poll",
            &json!({"ids": [live_run], "wait_s": 0}),
            &cancel,
        );
        match by_live_run {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "poll by live run_id must succeed: {output}");
                assert!(
                    output.contains("== a1 (swarm agent, run run-live-alpha) =="),
                    "{output}"
                );
                assert!(
                    output.contains("== a2 (swarm agent, run run-live-alpha) =="),
                    "{output}"
                );
                assert!(output.contains("finding-alpha"), "{output}");
            }
            other => panic!("expected Finished, got {other:?}"),
        }

        // Poll by live `agent_id` returns that member cleanly.
        let by_live_agent = poll(
            &port,
            "call-swarm-agent",
            "poll",
            &json!({"ids": ["a1"], "wait_s": 0}),
            &cancel,
        );
        match by_live_agent {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "{output}");
                assert!(output.contains("== a1 (swarm agent) =="), "{output}");
                assert!(output.contains("finding-alpha"), "{output}");
            }
            other => panic!("expected Finished, got {other:?}"),
        }

        // Poll archived `agent_id` WITHOUT supplying `swarm_run_id` falls back to `swarm_archive`.
        let by_arch_agent = poll(
            &port,
            "call-arch-agent",
            "poll",
            &json!({"ids": ["arch-1"], "wait_s": 0}),
            &cancel,
        );
        match by_arch_agent {
            ToolRun::Finished { output, is_error } => {
                assert!(
                    !is_error,
                    "archived agent poll without run_id must succeed: {output}"
                );
                assert!(output.contains("archived-one"), "{output}");
            }
            other => panic!("expected Finished, got {other:?}"),
        }

        // Poll archived `run_id` WITHOUT supplying `swarm_run_id` returns ALL archived members.
        let by_arch_run = poll(
            &port,
            "call-arch-run",
            "poll",
            &json!({"ids": [archived_run], "wait_s": 0}),
            &cancel,
        );
        match by_arch_run {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "archived run_id poll must succeed: {output}");
                assert!(output.contains("archived-one"), "{output}");
                assert!(output.contains("archived-two"), "{output}");
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }
}
