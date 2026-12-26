#![forbid(unsafe_code)]
//! Native project-dispatch DAG service: bounded head CAS commits, the
//! topology-board projection, owner decisions/memos/directives mutations, and
//! the background sweep that retires stale redline cards and stalled workers.
//!
//! Responsibility: own the read–transition–commit loop over
//! `project.dispatch.*`. Every transition runs in memory (through the pure
//! `tofu_project` and `tofu_channels_router` state machines) and is published
//! only inside one `project.dispatch.commit` head CAS transaction. Worker
//! spawn/abort effects are returned to the caller and are executed **after**
//! the commit wins, never before.
//!
//! Entry points: [`commit_dag_transition_with_cas`], [`topology_board`],
//! [`resolve_decision`], [`rework_memo`], [`revoke_directive`],
//! [`sweep_active_projects`], [`spawn_sweeper`].
//!
//! Invariants:
//! - One authority per fact: `task_nodes`/`decisions`/`decision_memos`/
//!   `scoped_directives` documents are the durable records; the project head
//!   carries only the active DAG pointer (`dagPump`).
//! - In-process concurrent transitions on the same `(owner, project)` serialize
//!   and coalesce through a cooperative per-project coordinator so parallel DAG
//!   worker completions combine into atomic head commits with zero in-process
//!   CAS conflicts. Cross-process conflicts refresh without arbitrary backoff
//!   whenever the remote head advances; [`MAX_HEAD_CAS_RETRIES`] bounds only
//!   consecutive stalled (no-progress) cross-process conflicts.
//! - Timestamps are caller-supplied (`now_ms` may be overridden for replay,
//!   defaulting to the host clock at the HTTP boundary only).

mod dispatch_events;
mod effects;
mod empty_retry;
mod lifecycle;
mod mutation_queue;
mod owner_mutations;
mod project_sweep;
mod runtime;
mod scheduler_builtins;
mod scheduler_sweep;
#[cfg(test)]
mod tests;
mod watchdog_review;
mod worker_stall;

pub use effects::*;
pub use lifecycle::*;
pub use mutation_queue::*;
pub use owner_mutations::*;
pub use project_sweep::*;
pub(crate) use runtime::{admit_dag, verify_dag_node};
pub use runtime::{settle_dag_worker, WorkerCompletion};
pub(crate) use scheduler_builtins::*;
pub use scheduler_sweep::*;
#[allow(unused_imports)]
pub(crate) use watchdog_review::*;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};

use tofu_channels_router::router::decision_gate::{
    pending_owner_decisions, resolve_redline_by_owner, sweep_stale_and_expired_decisions,
    trigger_optimistic_memo_rework, DecisionLifecycleState, OptimisticDecisionMemo,
    ProjectLivenessContext, StoredRedlineDecision, TimeoutFallbackAction,
};
use tofu_channels_router::router::scoped_directive::{mark_directive_revoked, ScopedDirective};
use tofu_project::dag_pump::{
    apply_redline_resolution_to_dag, cancel_directive_subtree, compile_dag_plan,
    compute_project_context_sha256, evaluate_coordinator_wake_if_settled, on_worker_code_complete,
    on_worker_verification_failed, on_worker_verified_success, pump_ready_frontier,
    reconcile_dag_revision, refresh_dependency_blockers, AbortWorkerCommand, CoordinatorWakeSignal,
    NodeInputSpec, RedlineNodeResolution, SpawnWorkerCommand, TransitionEffects,
};
use tofu_project::project_lifecycle::{FollowUpAction, ProjectLifecycle};
use tofu_project::topology_tracker::{
    build_topology_board_snapshot, mark_worker_running, record_worker_progress,
    sweep_stalled_workers, worker_exceeded_no_progress_budget, DagTaskNode, TaskNodeState,
    WORKER_NO_PROGRESS_BUDGET_MS,
};

use crate::routes::{
    local_now, now_millis, query_param, sha256_hex, sorted_json_sha256_hex, NativeRoutes,
    RouteStorageError,
};

/// Maximum consecutive stalled (no-progress) cross-process head-CAS conflicts
/// before aborting a non-convergent commit. In-process concurrent mutations
/// serialize and coalesce with zero CAS conflicts, and genuine cross-process
/// head progress never counts toward this bound.
pub const MAX_HEAD_CAS_RETRIES: usize = 8;
/// Background liveness Tick for stale-card retirement and stalled workers.
pub const DISPATCH_SWEEP_TICK: Duration = Duration::from_secs(15);

const HEAD_COLLECTION: &str = "head";
const HEADS_ROOT_ID: &str = "root";
use tofu_contracts::project_dispatch::HEAD_KEY_DAG_PUMP as DAG_STATE_KEY;
use tofu_contracts::project_dispatch::HEAD_KEY_PROJECT_LIFECYCLE as PROJECT_LIFECYCLE;
/// Head-state key of the last delivered coordinator wake (durable at-most-once).
const WAKE_MARKER_KEY: &str = "dispatchLastWake";
/// Bounded per-revision set of delivered wake markers so multiple distinct wakes
/// in the same revision (e.g., multiple failed/verifying nodes) do not overwrite
/// one another's deduplication state.
const DELIVERED_WAKES_KEY: &str = "dispatchDeliveredWakes";
const PAGE_ROWS: usize = 64;
/// The `proposed` directive list is a "recent" projection; the storage page
/// row bound (an external protocol constant) defines how many rows one page is.
const RECENT_DIRECTIVE_ROWS: usize = PAGE_ROWS;

// ── Error surface ──────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum DispatchError {
    Invalid(String),
    NotFound(String),
    Conflict(String),
    /// The composition has no resident execution owner for this transition.
    Unavailable(String),
    Storage(RouteStorageError),
}

impl DispatchError {
    pub fn message(&self) -> String {
        match self {
            Self::Invalid(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::Unavailable(message) => message.clone(),
            Self::Storage(error) => error.message.clone(),
        }
    }

    pub fn is_conflict(&self) -> bool {
        match self {
            Self::Conflict(_) => true,
            Self::Storage(error) => error.code == "database_conflict",
            _ => false,
        }
    }
}

impl From<RouteStorageError> for DispatchError {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

// ── Snapshot ───────────────────────────────────────────────────────────────

/// One consistent read of the project dispatch state plus the exact document
/// versions the CAS commit must fence.
#[derive(Debug, Clone, Default)]
pub struct DispatchSnapshot {
    pub head_revision: i64,
    pub head_value: Value,
    pub head_state: Map<String, Value>,
    pub dag_revision: u64,
    pub max_parallel_slots: usize,
    pub nodes: BTreeMap<String, DagTaskNode>,
    pub node_versions: BTreeMap<String, i64>,
    pub decisions: BTreeMap<String, StoredRedlineDecision>,
    pub decision_versions: BTreeMap<String, i64>,
    pub memos: BTreeMap<String, OptimisticDecisionMemo>,
    pub memo_versions: BTreeMap<String, i64>,
    extra_changes: Vec<Value>,
    pub directives: BTreeMap<String, ScopedDirective>,
    pub directive_versions: BTreeMap<String, i64>,
}

impl DispatchSnapshot {
    /// Active node ids of the current DAG revision (the head pointer).
    fn active_node_ids(&self) -> BTreeSet<String> {
        self.head_state
            .get(DAG_STATE_KEY)
            .and_then(Value::as_object)
            .and_then(|dag| dag.get("nodeIds"))
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Nodes of the active DAG revision only; retired revisions stay durable
    /// history but never appear on the live board.
    fn active_nodes(&self) -> BTreeMap<String, DagTaskNode> {
        let ids = self.active_node_ids();
        if ids.is_empty() {
            return self.nodes.clone();
        }
        self.nodes
            .iter()
            .filter(|(id, _)| ids.contains(*id))
            .map(|(id, node)| (id.clone(), node.clone()))
            .collect()
    }

    /// Publish a new active DAG pointer. Callers own the decision to bump the
    /// revision; this only records it with the exact node set that is active.
    pub fn set_dag_head(&mut self, dag_revision: u64, max_parallel_slots: usize, now_ms: i64) {
        let node_ids: Vec<String> = {
            let active = self.active_nodes();
            let mut ids: Vec<String> = if active.is_empty() {
                self.nodes.keys().cloned().collect()
            } else {
                active.keys().cloned().collect()
            };
            ids.sort();
            ids
        };
        self.set_dag_head_with_nodes(dag_revision, max_parallel_slots, node_ids, now_ms);
    }

    /// Record an explicit active node set (used by the revision publisher,
    /// which knows the compiled topology before its node documents exist).
    pub fn set_dag_head_with_nodes(
        &mut self,
        dag_revision: u64,
        max_parallel_slots: usize,
        mut node_ids: Vec<String>,
        now_ms: i64,
    ) {
        node_ids.sort();
        let dag = json!({
            "dagRevision": dag_revision,
            "maxParallelSlots": max_parallel_slots,
            "nodeIds": node_ids,
            "updatedAtMs": now_ms,
            "needsSweep": true,
        });
        self.head_state.insert(DAG_STATE_KEY.to_owned(), dag);
        self.dag_revision = dag_revision;
        self.max_parallel_slots = max_parallel_slots;
    }
}

// ── Storage reads ──────────────────────────────────────────────────────────

fn owner_payload(user_id: i64, project_path: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(user_id));
    payload.insert(
        "project_path".to_owned(),
        Value::String(project_path.to_owned()),
    );
    payload
}

/// Document identity charset of the dispatch contract
/// (`[A-Za-z0-9._:-]{1,256}`). Validated before a write so an invalid id is a
/// caller error, never a silent rename.
fn is_dispatch_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The `{owner}:{sha256(project)}:{collection}:` prefix of every child document
/// key, computed locally so a page's opaque key can be mapped back to its id.
fn document_key_prefix(user_id: i64, project_path: &str, collection: &str) -> String {
    format!(
        "{user_id}:{}:{collection}:",
        sha256_hex(project_path.as_bytes())
    )
}

async fn read_head(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
) -> Result<(i64, Value, Map<String, Value>), DispatchError> {
    let mut payload = owner_payload(user_id, project_path);
    payload.insert(
        "collection".to_owned(),
        Value::String(HEAD_COLLECTION.to_owned()),
    );
    payload.insert("id".to_owned(), Value::String(HEADS_ROOT_ID.to_owned()));
    let raw = routes.query("project.dispatch.get", payload).await?;
    if raw.is_null() {
        return Ok((0, Value::Null, Map::new()));
    }
    let version = raw
        .get("version")
        .and_then(Value::as_i64)
        .filter(|version| *version > 0)
        .ok_or_else(|| DispatchError::Conflict("Invalid dispatch head version".into()))?;
    let value = raw.get("value").cloned().unwrap_or(Value::Null);
    if value["owner"] != user_id || value["projectPath"] != project_path {
        return Err(DispatchError::Conflict(
            "Dispatch head ownership mismatch".into(),
        ));
    }
    let state = value
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok((version, value, state))
}

fn dispatch_list_payload(
    user_id: i64,
    project_path: &str,
    collection: &str,
    after_key: &str,
) -> Map<String, Value> {
    let mut payload = owner_payload(user_id, project_path);
    payload.insert(
        "collection".to_owned(),
        Value::String(collection.to_owned()),
    );
    payload.insert("prefix".to_owned(), Value::String(String::new()));
    payload.insert("after_key".to_owned(), Value::String(after_key.to_owned()));
    payload.insert("limit".to_owned(), Value::from(PAGE_ROWS as i64));
    payload.insert("include_value".to_owned(), Value::Bool(true));
    payload
}

async fn read_document(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    collection: &str,
    id: &str,
) -> Result<Option<(i64, Value)>, DispatchError> {
    let mut payload = owner_payload(user_id, project_path);
    payload.insert(
        "collection".to_owned(),
        Value::String(collection.to_owned()),
    );
    payload.insert("id".to_owned(), Value::String(id.to_owned()));
    let raw = routes.query("project.dispatch.get", payload).await?;
    if raw.is_null() {
        return Ok(None);
    }
    let version = raw.get("version").and_then(Value::as_i64).unwrap_or(0);
    let value = raw.get("value").cloned().unwrap_or(Value::Null);
    Ok(Some((version, value)))
}

async fn read_selected_documents<T, F>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    collection: &str,
    ids: Vec<String>,
    parse: F,
) -> Result<(BTreeMap<String, T>, BTreeMap<String, i64>), DispatchError>
where
    F: Fn(&Value) -> Result<T, String>,
{
    let mut values = BTreeMap::new();
    let mut versions = BTreeMap::new();
    if ids.is_empty() {
        return Ok((values, versions));
    }
    let payloads: Vec<Map<String, Value>> = ids
        .iter()
        .map(|id| {
            let mut payload = owner_payload(user_id, project_path);
            payload.insert(
                "collection".to_owned(),
                Value::String(collection.to_owned()),
            );
            payload.insert("id".to_owned(), Value::String(id.clone()));
            payload
        })
        .collect();
    let raws = routes.query_many("project.dispatch.get", payloads).await?;
    for (id, raw) in ids.into_iter().zip(raws) {
        if raw.is_null() {
            continue;
        }
        let version = raw.get("version").and_then(Value::as_i64).unwrap_or(0);
        let value = raw.get("value").unwrap_or(&Value::Null);
        let parsed = parse(value)
            .map_err(|error| DispatchError::Invalid(format!("{collection}/{id}: {error}")))?;
        values.insert(id.clone(), parsed);
        versions.insert(id, version);
    }
    Ok((values, versions))
}

async fn read_collection_with_first_page<T, F>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    collection: &str,
    first_page: Option<Value>,
    parse: F,
) -> Result<(BTreeMap<String, T>, BTreeMap<String, i64>), DispatchError>
where
    F: Fn(&Value) -> Result<T, String>,
{
    let prefix = document_key_prefix(user_id, project_path, collection);
    let mut values = BTreeMap::new();
    let mut versions = BTreeMap::new();
    let mut missing_value_ids = Vec::new();
    let mut after_key = String::new();
    let mut pending_page = first_page;

    loop {
        let page = match pending_page.take() {
            Some(page) => page,
            None => {
                routes
                    .query(
                        "project.dispatch.list",
                        dispatch_list_payload(user_id, project_path, collection, &after_key),
                    )
                    .await?
            }
        };
        let Some(entries) = page.as_array() else {
            return Err(DispatchError::Invalid(
                "Invalid project dispatch page".into(),
            ));
        };
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            let Some(key) = entry.get("key").and_then(Value::as_str) else {
                return Err(DispatchError::Invalid(
                    "Invalid project dispatch page cursor".into(),
                ));
            };
            let Some(id) = key.strip_prefix(prefix.as_str()) else {
                continue;
            };
            if let Some(value) = entry.get("value") {
                let version = entry.get("version").and_then(Value::as_i64).unwrap_or(0);
                let parsed = parse(value).map_err(|error| {
                    DispatchError::Invalid(format!("{collection}/{id}: {error}"))
                })?;
                values.insert(id.to_owned(), parsed);
                versions.insert(id.to_owned(), version);
            } else {
                missing_value_ids.push(id.to_owned());
            }
        }
        let last = entries
            .last()
            .and_then(|entry| entry.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if last.is_empty() || last == after_key {
            break;
        }
        after_key = last.to_owned();
        if entries.len() < PAGE_ROWS {
            break;
        }
    }

    if !missing_value_ids.is_empty() {
        let (fetched_values, fetched_versions) = read_selected_documents(
            routes,
            user_id,
            project_path,
            collection,
            missing_value_ids,
            parse,
        )
        .await?;
        values.extend(fetched_values);
        versions.extend(fetched_versions);
    }

    Ok((values, versions))
}

async fn read_collection<T, F>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    collection: &str,
    parse: F,
) -> Result<(BTreeMap<String, T>, BTreeMap<String, i64>), DispatchError>
where
    F: Fn(&Value) -> Result<T, String>,
{
    read_collection_with_first_page(routes, user_id, project_path, collection, None, parse).await
}

/// Read one project's dispatch snapshot. All reads are consistent with the
/// returned head revision as the optimistic snapshot witness.
pub async fn load_snapshot(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
) -> Result<DispatchSnapshot, DispatchError> {
    let (head_revision, head_value, head_state) = read_head(routes, user_id, project_path).await?;
    let active_node_ids: Vec<String> = head_state
        .get(DAG_STATE_KEY)
        .and_then(Value::as_object)
        .and_then(|dag| dag.get("nodeIds"))
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let parse_node = |value: &Value| {
        serde_json::from_value::<DagTaskNode>(value.clone()).map_err(|error| error.to_string())
    };
    let parse_decision = |value: &Value| {
        serde_json::from_value::<StoredRedlineDecision>(value.clone())
            .map_err(|error| error.to_string())
    };
    let parse_memo = |value: &Value| {
        serde_json::from_value::<OptimisticDecisionMemo>(value.clone())
            .map_err(|error| error.to_string())
    };
    let parse_directive = |value: &Value| {
        serde_json::from_value::<ScopedDirective>(value.clone()).map_err(|error| error.to_string())
    };

    let (
        (nodes, node_versions),
        (decisions, decision_versions),
        (memos, memo_versions),
        (directives, directive_versions),
    ) = if !active_node_ids.is_empty() {
        let nodes_fut = read_selected_documents(
            routes,
            user_id,
            project_path,
            "task_nodes",
            active_node_ids,
            parse_node,
        );
        let collections_fut = async {
            let pages = routes
                .query_many(
                    "project.dispatch.list",
                    vec![
                        dispatch_list_payload(user_id, project_path, "decisions", ""),
                        dispatch_list_payload(user_id, project_path, "decision_memos", ""),
                        dispatch_list_payload(user_id, project_path, "scoped_directives", ""),
                    ],
                )
                .await?;
            let mut page_iter = pages.into_iter();
            let decisions_page = page_iter.next();
            let memos_page = page_iter.next();
            let directives_page = page_iter.next();
            tokio::try_join!(
                read_collection_with_first_page(
                    routes,
                    user_id,
                    project_path,
                    "decisions",
                    decisions_page,
                    parse_decision,
                ),
                read_collection_with_first_page(
                    routes,
                    user_id,
                    project_path,
                    "decision_memos",
                    memos_page,
                    parse_memo,
                ),
                read_collection_with_first_page(
                    routes,
                    user_id,
                    project_path,
                    "scoped_directives",
                    directives_page,
                    parse_directive,
                ),
            )
        };
        let (nodes, (decisions, memos, directives)) = tokio::try_join!(nodes_fut, collections_fut)?;
        (nodes, decisions, memos, directives)
    } else {
        let pages = routes
            .query_many(
                "project.dispatch.list",
                vec![
                    dispatch_list_payload(user_id, project_path, "task_nodes", ""),
                    dispatch_list_payload(user_id, project_path, "decisions", ""),
                    dispatch_list_payload(user_id, project_path, "decision_memos", ""),
                    dispatch_list_payload(user_id, project_path, "scoped_directives", ""),
                ],
            )
            .await?;
        let mut page_iter = pages.into_iter();
        let nodes_page = page_iter.next();
        let decisions_page = page_iter.next();
        let memos_page = page_iter.next();
        let directives_page = page_iter.next();
        tokio::try_join!(
            read_collection_with_first_page(
                routes,
                user_id,
                project_path,
                "task_nodes",
                nodes_page,
                parse_node,
            ),
            read_collection_with_first_page(
                routes,
                user_id,
                project_path,
                "decisions",
                decisions_page,
                parse_decision,
            ),
            read_collection_with_first_page(
                routes,
                user_id,
                project_path,
                "decision_memos",
                memos_page,
                parse_memo,
            ),
            read_collection_with_first_page(
                routes,
                user_id,
                project_path,
                "scoped_directives",
                directives_page,
                parse_directive,
            ),
        )?
    };

    let dag = head_state
        .get(DAG_STATE_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let dag_revision = dag.get("dagRevision").and_then(Value::as_u64).unwrap_or(0);
    let max_parallel_slots = dag
        .get("maxParallelSlots")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(0);

    Ok(DispatchSnapshot {
        head_revision,
        head_value,
        head_state,
        dag_revision,
        max_parallel_slots,
        nodes,
        node_versions,
        decisions,
        decision_versions,
        memos,
        memo_versions,
        directives,
        directive_versions,
        extra_changes: Vec::new(),
    })
}

/// Batched fast-path redline snapshot loader for Attention Center.
///
/// Issues a single pipelined `query_many_results("project.dispatch.list", ...)`
/// for `"decisions"` across all `project_paths`. Projects with zero pending
/// owner decisions return `Ok(None)` without loading `head`, `task_nodes`,
/// `decision_memos`, or `scoped_directives`; only projects with at least one
/// pending decision load the full snapshot for `live_redline_decisions`
/// validation.
pub async fn load_live_redline_snapshots_batch(
    routes: &NativeRoutes,
    user_id: i64,
    project_paths: &[String],
    now_ms: i64,
) -> Vec<(String, Result<Option<DispatchSnapshot>, DispatchError>)> {
    if project_paths.is_empty() {
        return Vec::new();
    }
    let payloads: Vec<Map<String, Value>> = project_paths
        .iter()
        .map(|pp| dispatch_list_payload(user_id, pp, "decisions", ""))
        .collect();
    let first_pages = routes
        .query_many_results("project.dispatch.list", payloads)
        .await;
    let parse_decision = |value: &Value| {
        serde_json::from_value::<StoredRedlineDecision>(value.clone())
            .map_err(|error| error.to_string())
    };
    let tasks = project_paths
        .iter()
        .zip(first_pages)
        .map(|(pp, first_page_res)| {
            let pp_owned = pp.clone();
            async move {
                let first_page = match first_page_res {
                    Ok(page) => page,
                    Err(err) => return (pp_owned, Err(DispatchError::Storage(err))),
                };
                let (decisions, _) = match read_collection_with_first_page(
                    routes,
                    user_id,
                    &pp_owned,
                    "decisions",
                    Some(first_page),
                    parse_decision,
                )
                .await
                {
                    Ok(pair) => pair,
                    Err(err) => return (pp_owned, Err(err)),
                };
                if pending_owner_decisions(&decisions, now_ms).is_empty() {
                    return (pp_owned, Ok(None));
                }
                match load_snapshot(routes, user_id, &pp_owned).await {
                    Ok(snap) => (pp_owned, Ok(Some(snap))),
                    Err(err) => (pp_owned, Err(err)),
                }
            }
        });
    futures_util::future::join_all(tasks).await
}

/// Resolve the optional `project_path` query parameter for the plural
/// `projects/*` endpoints.
pub fn query_project_path(query: Option<&str>) -> Result<String, DispatchError> {
    query_param(query, "project_path")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| DispatchError::Invalid("project_path query parameter is required".into()))
}
