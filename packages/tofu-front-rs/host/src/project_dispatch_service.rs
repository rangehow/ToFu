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
mod empty_retry;
mod runtime;
mod worker_stall;
pub(crate) use runtime::{admit_dag, verify_dag_node};
pub use runtime::{settle_dag_worker, WorkerCompletion};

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

// ── CAS publication ────────────────────────────────────────────────────────

fn doc_change(
    collection: &str,
    id: &str,
    expected_version: i64,
    value: Value,
) -> Result<Value, DispatchError> {
    if !is_dispatch_identity(id) {
        return Err(DispatchError::Invalid(format!(
            "Document id '{id}' in '{collection}' is not a valid dispatch identity \
             ([A-Za-z0-9._:-], 1..=256 chars)"
        )));
    }
    Ok(json!({
        "collection": collection,
        "id": id,
        "expected_version": expected_version,
        "value": value,
    }))
}

fn collect_changes<T>(
    collection: &str,
    prev: &BTreeMap<String, T>,
    next: &BTreeMap<String, T>,
    versions: &BTreeMap<String, i64>,
) -> Result<Vec<Value>, DispatchError>
where
    T: PartialEq + serde::Serialize,
{
    let mut changes = Vec::new();
    for (id, value) in next {
        if prev.get(id) == Some(value) {
            continue;
        }
        let expected = versions.get(id).copied().unwrap_or(0);
        changes.push(doc_change(
            collection,
            id,
            expected,
            serde_json::to_value(value).map_err(|error| {
                DispatchError::Invalid(format!("cannot serialize {collection}/{id}: {error}"))
            })?,
        )?);
    }
    Ok(changes)
}

fn lifecycle_from_state(state: &Map<String, Value>) -> Result<ProjectLifecycle, DispatchError> {
    match state.get(PROJECT_LIFECYCLE) {
        None => Ok(ProjectLifecycle::default()),
        Some(value) => serde_json::from_value(value.clone()).map_err(|error| {
            DispatchError::Conflict(format!("Invalid project lifecycle record: {error}"))
        }),
    }
}

pub(crate) async fn admits_new_project_work(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<bool, DispatchError> {
    let (_, _, state) = read_head(routes, owner, project).await?;
    Ok(lifecycle_from_state(&state)?.admits_new_work())
}

async fn legacy_open_assignments(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<Vec<String>, DispatchError> {
    let (assignments, _) = read_collection(routes, owner, project, "assignments", |value| {
        Ok(value.clone())
    })
    .await?;
    Ok(assignments
        .into_iter()
        .filter_map(|(id, row)| {
            let closed = row["grant"]["revoked"] == true
                || row["review"]["decision"] == "reject"
                || matches!(
                    row["delivery"]["status"].as_str(),
                    Some("delivered" | "closed")
                );
            (!closed).then_some(id)
        })
        .collect())
}

async fn lifecycle_projection(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    snapshot: &DispatchSnapshot,
) -> Result<Value, DispatchError> {
    let lifecycle = lifecycle_from_state(&snapshot.head_state)?;
    let open_nodes: Vec<_> = snapshot
        .active_nodes()
        .into_values()
        .filter(|node| !node.state.is_terminal())
        .map(|node| json!({"nodeId": node.node_id, "title": node.title, "state": node.state}))
        .collect();
    let open_decisions: Vec<_> = live_redline_decisions(snapshot, now_millis())
        .into_iter()
        .map(|decision| decision.decision_id)
        .collect();
    let open_assignments =
        if lifecycle.state == tofu_project::project_lifecycle::ProjectFollowUp::Archived {
            legacy_open_assignments(routes, owner, project).await?
        } else {
            Vec::new()
        };
    Ok(json!({
        "state": lifecycle.display_state(!open_nodes.is_empty() || !open_decisions.is_empty() || !open_assignments.is_empty()),
        "revision": lifecycle.revision,
        "dagRevision": snapshot.dag_revision,
        "reason": lifecycle.reason,
        "updatedAtMs": lifecycle.updated_at_ms,
        "acceptsNewWork": lifecycle.admits_new_work(),
        "openNodes": open_nodes,
        "openDecisionIds": open_decisions,
        "openAssignmentIds": open_assignments,
    }))
}

pub(crate) async fn project_lifecycle(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
) -> Result<Value, DispatchError> {
    lifecycle_projection(
        routes,
        user_id,
        project_path,
        &load_snapshot(routes, user_id, project_path).await?,
    )
    .await
}

pub(crate) async fn office_project_follow_up(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<Value, DispatchError> {
    let (_, _, head) = read_head(routes, owner, project).await?;
    let lifecycle = lifecycle_from_state(&head)?;
    if lifecycle.state != tofu_project::project_lifecycle::ProjectFollowUp::Archived {
        return Ok(json!(lifecycle.display_state(false)));
    }
    Ok(project_lifecycle(routes, owner, project).await?["state"].clone())
}

pub(crate) struct FollowUpChange<'a> {
    pub action: FollowUpAction,
    pub expected_revision: u64,
    pub reason: &'a str,
    pub command_id: &'a str,
    pub delegated: Option<DelegatedFollowUp<'a>>,
}

pub(crate) struct DelegatedFollowUp<'a> {
    conversation: &'a str,
    turn: &'a str,
    tenant: Option<&'a str>,
    evidence_revision: Option<u64>,
}

pub async fn router_project_follow_up(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    turn: &str,
    tenant: Option<&str>,
    arguments: &Value,
) -> Result<Value, DispatchError> {
    let raw_path = arguments["projectPath"].as_str().unwrap_or_default();
    let project =
        tofu_channels_router::router::scoped_directive::normalize_exact_project_path(raw_path)
            .map_err(DispatchError::Invalid)?;
    if crate::routes::projects::coordinator_conversation_id(routes, owner, &project)
        .await
        .is_none()
    {
        return Err(DispatchError::NotFound(
            "Owned project coordinator unavailable".into(),
        ));
    }
    if arguments["action"] == "get" {
        if !crate::routes::router::allows_project_follow_up(routes, owner, conversation, tenant)
            .await
        {
            return Err(DispatchError::Conflict(
                "Current owner delegation does not authorize project follow-up".into(),
            ));
        }
        return project_lifecycle(routes, owner, &project).await;
    }
    let action = serde_json::from_value(arguments["action"].clone())
        .map_err(|_| DispatchError::Invalid("Invalid project lifecycle action".into()))?;
    let required = |field: &str, max: usize| {
        arguments[field]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.chars().count() <= max)
            .ok_or_else(|| DispatchError::Invalid(format!("{field} is required")))
    };
    let expected_revision = arguments["expectedRevision"]
        .as_u64()
        .ok_or_else(|| DispatchError::Invalid("expectedRevision is required".into()))?;
    change_project_lifecycle(
        routes,
        owner,
        &project,
        FollowUpChange {
            action,
            expected_revision,
            reason: required("reason", 4096)?,
            command_id: required("idempotencyKey", 256)?,
            delegated: Some(DelegatedFollowUp {
                conversation,
                turn,
                tenant,
                evidence_revision: arguments["evidenceDagRevision"].as_u64(),
            }),
        },
    )
    .await
}

pub(crate) async fn change_project_lifecycle(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    change: FollowUpChange<'_>,
) -> Result<Value, DispatchError> {
    let (
        FollowUpChange {
            action,
            expected_revision,
            reason,
            command_id,
            delegated,
        },
        now_ms,
    ) = (change, now_millis());
    // The receipt is scoped to the project and preserves the original state
    // transition even after a later pause or restore.
    let event_id = format!("lifecycle:{}", sha256_hex(command_id.as_bytes()));
    let actor = delegated.as_ref().map(|source| json!({
        "conversationId": source.conversation, "turnId": source.turn, "evidenceDagRevision": source.evidence_revision,
    })).unwrap_or(json!("owner"));
    let event_input = json!({"fromRevision": expected_revision, "target": action.target(), "reason": reason, "actor": actor});
    let _turn = enter_exclusive(project_queue_key(routes, user_id, project_path)).await;
    let mut stalled_conflicts = 0usize;
    let mut last_conflict_head_rev: Option<i64> = None;
    loop {
        let snapshot = load_snapshot(routes, user_id, project_path).await?;
        if let Some(prev_rev) = last_conflict_head_rev.take() {
            if snapshot.head_revision > prev_rev {
                stalled_conflicts = 0;
            } else {
                stalled_conflicts += 1;
                if stalled_conflicts >= MAX_HEAD_CAS_RETRIES {
                    return Err(DispatchError::Conflict(
                        "A concurrent project update prevented the follow-up change".into(),
                    ));
                }
            }
        }
        if let Some((_version, event)) =
            read_document(routes, user_id, project_path, "lifecycle_events", &event_id).await?
        {
            if event.get("input") != Some(&event_input) {
                return Err(DispatchError::Conflict(
                    "This request key already names a different lifecycle change".into(),
                ));
            }
            return lifecycle_projection(routes, user_id, project_path, &snapshot).await;
        }
        if let Some(source) = &delegated {
            if action == FollowUpAction::Resume
                || !crate::routes::router::allows_project_follow_up(
                    routes,
                    user_id,
                    source.conversation,
                    source.tenant,
                )
                .await
            {
                return Err(DispatchError::Conflict(
                    "Current owner delegation does not authorize this project action".into(),
                ));
            }
            if action == FollowUpAction::Archive {
                let nodes = snapshot.active_nodes();
                if source.evidence_revision != Some(snapshot.dag_revision)
                    || nodes.is_empty()
                    || !nodes
                        .values()
                        .all(|node| matches!(node.state, TaskNodeState::Succeeded { .. }))
                    || !legacy_open_assignments(routes, user_id, project_path)
                        .await?
                        .is_empty()
                    || snapshot.decisions.values().any(|decision| {
                        matches!(decision.state, DecisionLifecycleState::PendingOwner { .. })
                    })
                {
                    return Err(DispatchError::Conflict("Autonomous archival requires a current, fully verified DAG with no open decisions".into()));
                }
            }
        }
        let current = lifecycle_from_state(&snapshot.head_state)?;
        if delegated.is_some()
            && current.state == tofu_project::project_lifecycle::ProjectFollowUp::Archived
            && action != FollowUpAction::Archive
        {
            return Err(DispatchError::Conflict(
                "Restoring archived follow-up requires the owner".into(),
            ));
        }
        if current.revision != expected_revision {
            return Err(DispatchError::Conflict(
                "Project follow-up state changed. Reload it before retrying.".into(),
            ));
        }
        let lifecycle = ProjectLifecycle {
            state: action.target(),
            revision: current.revision.checked_add(1).ok_or_else(|| {
                DispatchError::Conflict("Project lifecycle revision exhausted".into())
            })?,
            reason: reason.to_owned(),
            updated_at_ms: now_ms,
            evidence_turn_id: delegated.as_ref().map(|source| source.turn.to_owned()),
        };
        let mut next = snapshot;
        let mut payload = owner_payload(user_id, project_path);
        payload.insert("expected_revision".into(), json!(next.head_revision));
        next.head_state
            .insert(PROJECT_LIFECYCLE.into(), json!(lifecycle));
        payload.insert("head".into(), json!(next.head_state));
        payload.insert(
            "changes".into(),
            json!([doc_change(
                "lifecycle_events",
                &event_id,
                0,
                json!({"input": event_input, "projectLifecycle": lifecycle, "actor": actor}),
            )?]),
        );
        // The event's unique key plus the head CAS are the durable replay
        // fence. Each retry may carry a different head revision.
        match routes
            .command("project.dispatch.commit", payload, None)
            .await
        {
            Ok(_) => return lifecycle_projection(routes, user_id, project_path, &next).await,
            Err(error) if error.code == "database_conflict" => {
                last_conflict_head_rev = Some(next.head_revision);
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// The execution owner's command surface for DAG transition effects. The host
/// never creates sessions itself; a composition that owns resident execution
/// attaches this port. Implementations must be idempotent on
/// `SpawnWorkerCommand::spawn_idempotency_key` because a lost HTTP response can
/// replay the same committed transition.
pub enum WorkerProbe {
    Unknown,
    Active,
    Stalled,
    Settled {
        success: bool,
        detail: String,
        checkpoint_sha: Option<String>,
    },
}

/// Outcome of one coordinator wake attempt, recorded as the `outcome` field of
/// the `coordinator.wake` lead-audit record (`docs/LOGGING.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorWakeOutcome {
    Dispatched,
    Steered,
    Queued,
    Noop,
}

impl CoordinatorWakeOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dispatched => "dispatched",
            Self::Steered => "steered",
            Self::Queued => "queued",
            Self::Noop => "noop",
        }
    }
}

/// Record one coordinator wake attempt on the durable lead-audit stream
/// (`coordinator.wake`, `docs/LOGGING.md`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_coordinator_wake_attempt(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    target_conv: &str,
    wake_key: &str,
    outcome: &str,
    reason: &str,
    error: Option<&str>,
) {
    dispatch_events::record_coordinator_wake(
        &routes.logs_dir(),
        owner,
        project,
        target_conv,
        wake_key,
        outcome,
        reason,
        error,
    );
}

/// Forward-progress evidence beyond tool steps. A live attempt that thinks,
/// generates or streams output advances `assistant_units` without ever calling
/// a tool, which is what separates real work from a wedged turn that only
/// keeps its durable claim alive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerProgress {
    /// Monotone count of assistant output units the owner observed for this
    /// attempt (streamed segments / tokens). `0` means "no evidence".
    pub assistant_units: u64,
}

/// Verification request handed to the execution owner when a writable or
/// acceptance-checked node enters `Verifying`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyNodeCommand {
    pub dag_revision: u64,
    pub node_id: String,
    pub worker_conv_id: String,
    pub checkpoint_sha: Option<String>,
    pub write_scopes: Vec<String>,
    pub acceptance_checks: Vec<String>,
}

/// Deterministic verification outcome produced by `DispatchEffectPort::verify_node`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationOutcome {
    pub passed: bool,
    pub landed_sha: Option<String>,
    pub evidence: String,
}

pub trait DispatchEffectPort: Send + Sync + 'static {
    fn probe_worker(&self, _owner: i64, _conversation: &str) -> Result<WorkerProbe, String> {
        Ok(WorkerProbe::Unknown)
    }

    /// Forward-progress evidence the execution owner can prove beyond tool
    /// cadence. `None` (the default) means the owner has no such counter, and
    /// the sweeper falls back to the node's own step/file counters — the
    /// no-progress budget still bounds a wedged turn, it just cannot credit
    /// tool-silent generation.
    fn worker_progress(&self, _owner: i64, _conversation: &str) -> Option<WorkerProgress> {
        None
    }
    fn verify_node(
        &self,
        _owner: i64,
        _project: &str,
        _command: &VerifyNodeCommand,
    ) -> Result<Option<VerificationOutcome>, String> {
        Ok(None)
    }
    fn wake_coordinator(
        &self,
        _owner: i64,
        _project: &str,
        _conversation: &str,
        _key: &str,
        _brief: &str,
    ) -> Result<CoordinatorWakeOutcome, String> {
        Ok(CoordinatorWakeOutcome::Noop)
    }

    /// Notify the active execution owner (`tofu-engine serve` or embedded
    /// `NativeExecutionHost`) that a live steer was committed for `task_id`.
    fn notify_steer(
        &self,
        _owner: i64,
        _task_id: &str,
        _command_id: &str,
        _text: &str,
        _author: Option<&Value>,
    ) -> bool {
        false
    }

    /// Wake the resident execution host (`tofu-engine serve`) so newly
    /// dispatched worker jobs or queued conversation items on an idle lane
    /// start immediately without waiting for the next horizon tick.
    fn wake_resident(&self, _owner: i64) -> bool {
        false
    }

    fn abort_worker(
        &self,
        owner_user_id: i64,
        project_path: &str,
        command: &AbortWorkerCommand,
    ) -> Result<(), String>;
    fn spawn_worker(
        &self,
        owner_user_id: i64,
        project_path: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<(), String>;
}

/// What the host actually executed after a commit won.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectReport {
    pub aborted: Vec<String>,
    pub spawned: Vec<String>,
    pub wake: Option<String>,
    pub wake_target: Option<String>,
    pub errors: Vec<String>,
    pub(crate) has_retryable_errors: bool,
    pub(crate) retired_wake_fault: Option<String>,
}

/// Classify permanent `coordinator_wake` configuration/lifecycle errors that
/// will never succeed on subsequent 15 s ticks so `replay_effects` retires them
/// and surfaces an explicit fault instead of retrying infinitely.
pub(crate) fn is_permanent_coordinator_wake_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("permanent:")
        || lower.contains("no selected model")
        || lower.contains("missing_model")
        || lower.contains("model is required")
        || lower.contains("no model configured")
        || lower.contains("archived")
        || lower.contains("does not admit new work")
        || lower.contains("conversation not found")
        || lower.contains("conversation_not_found")
        || lower.contains("database_not_found")
        || lower.contains("invalid owner")
        || lower.contains("workspace path is not available")
        || lower.contains("permission denied")
}

impl EffectReport {
    pub fn is_empty(&self) -> bool {
        self.aborted.is_empty()
            && self.spawned.is_empty()
            && self.wake.is_none()
            && self.errors.is_empty()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "aborted": self.aborted,
            "spawned": self.spawned,
            "wake": self.wake,
            "wakeTarget": self.wake_target,
            "errors": self.errors,
        })
    }
}

/// Durable identity of one wake, used to deliver it at most once per DAG
/// revision even when the same transition is replayed after a lost response.
fn wake_marker_key(signal: &CoordinatorWakeSignal) -> String {
    match signal {
        CoordinatorWakeSignal::DagAllTerminal { dag_revision, .. } => {
            format!("dag_all_terminal:r{dag_revision}")
        }
        CoordinatorWakeSignal::NodeExhaustedRetries {
            dag_revision,
            failed_node_id,
            ..
        } => format!("node_exhausted_retries:r{dag_revision}:{failed_node_id}"),
        CoordinatorWakeSignal::NodeAwaitingVerification {
            dag_revision,
            node_id,
            worker_conv_id,
            ..
        } => format!("node_awaiting_verification:r{dag_revision}:{node_id}:{worker_conv_id}"),
    }
}

fn wake_reason(signal: &CoordinatorWakeSignal) -> String {
    match signal {
        CoordinatorWakeSignal::DagAllTerminal { .. } => "dag_all_terminal".to_owned(),
        CoordinatorWakeSignal::NodeExhaustedRetries { failed_node_id, .. } => {
            format!("node_exhausted_retries:{failed_node_id}")
        }
        CoordinatorWakeSignal::NodeAwaitingVerification { node_id, .. } => {
            format!("node_awaiting_verification:{node_id}")
        }
    }
}

/// Execute a committed transition's effects. The caller must invoke this only
/// after [`commit_with_cas_inner`] returned `Ok`; the function itself cannot
/// observe the commit, so the ordering lives in the one wrapper below.
///
/// Order is contractual: aborts free worker slots first, spawns fill them next,
/// and the coordinator wake is delivered last so the L1 sees the settled state.
pub async fn apply_transition_effects(
    routes: &NativeRoutes,
    port: Option<Arc<dyn DispatchEffectPort>>,
    user_id: i64,
    project_path: &str,
    effects: TransitionEffects,
) -> EffectReport {
    let TransitionEffects {
        spawn_commands,
        abort_commands,
        coordinator_wake,
    } = effects;
    let mut report = EffectReport::default();
    if !abort_commands.is_empty() || !spawn_commands.is_empty() {
        match port.clone() {
            Some(port) => {
                let owner = user_id;
                let project = project_path.to_owned();
                let abort_port = Arc::clone(&port);
                let abort_project = project.clone();
                let joined = crate::spawn_blocking(move || {
                    let mut report = EffectReport::default();
                    let mut aborted: BTreeSet<String> = BTreeSet::new();
                    for command in &abort_commands {
                        if !aborted.insert(command.worker_conv_id.clone()) {
                            continue;
                        }
                        match abort_port.abort_worker(owner, &abort_project, command) {
                            Ok(()) => report.aborted.push(command.worker_conv_id.clone()),
                            Err(error) => report
                                .errors
                                .push(format!("abort worker {}: {error}", command.node_id)),
                        }
                    }
                    report
                })
                .await;
                match joined {
                    Ok(applied) => {
                        if !applied.errors.is_empty() {
                            report.has_retryable_errors = true;
                        }
                        report.aborted = applied.aborted;
                        report.errors.extend(applied.errors);
                    }
                    Err(error) => {
                        report.has_retryable_errors = true;
                        report
                            .errors
                            .push(format!("dispatch effect worker task failed: {error}"));
                    }
                }
                let mut started = BTreeSet::new();
                let mut jobs = tokio::task::JoinSet::new();
                for command in spawn_commands {
                    if !started.insert(command.spawn_idempotency_key.clone()) {
                        continue;
                    }
                    if matches!(
                        command.isolation,
                        tofu_project::write_lease_arbiter::WriteIsolationMode::IsolatedTaskWorktree { .. }
                    ) && !command.write_scopes.is_empty()
                    {
                        routes.notify_project_path_overlap(
                            owner,
                            &project,
                            &command.write_scopes,
                            Some(&command.node_id),
                        );
                    }
                    let project = project.clone();
                    let port = Arc::clone(&port);
                    jobs.spawn_blocking(move || {
                        port.spawn_worker(owner, &project, &command)
                            .map(|_| command.spawn_idempotency_key)
                            .map_err(|error| format!("spawn worker {}: {error}", command.node_id))
                    });
                }
                while let Some(result) = jobs.join_next().await {
                    match result {
                        Ok(Ok(key)) => report.spawned.push(key),
                        Ok(Err(error)) => {
                            report.has_retryable_errors = true;
                            report.errors.push(error);
                        }
                        Err(error) => {
                            report.has_retryable_errors = true;
                            report
                                .errors
                                .push(format!("dispatch spawn task failed: {error}"));
                        }
                    }
                }
                report.spawned.sort();
            }
            None => {
                report.has_retryable_errors = true;
                for command in &abort_commands {
                    report.errors.push(format!(
                        "dispatch_effect_port_unavailable: cannot abort worker {} for node {}",
                        command.worker_conv_id, command.node_id
                    ));
                }
                for command in &spawn_commands {
                    report.errors.push(format!(
                        "dispatch_effect_port_unavailable: cannot spawn worker for node {} (key {})",
                        command.node_id, command.spawn_idempotency_key
                    ));
                }
            }
        }
    }

    if let Some(signal) = coordinator_wake {
        let reason = wake_reason(&signal);
        if let Ok((_, _, head_state)) = read_head(routes, user_id, project_path).await {
            if lifecycle_from_state(&head_state).ok().is_some_and(|lc| {
                lc.state == tofu_project::project_lifecycle::ProjectFollowUp::Archived
            }) {
                let has_open_work = load_snapshot(routes, user_id, project_path)
                    .await
                    .ok()
                    .is_some_and(|snapshot| {
                        snapshot
                            .active_nodes()
                            .into_values()
                            .any(|node| !node.state.is_terminal())
                            || !live_redline_decisions(&snapshot, now_millis()).is_empty()
                    });
                if !has_open_work {
                    let fault =
                        format!("coordinator wake (retired): project '{project_path}' is archived");
                    eprintln!("tofu-front-host: {fault}");
                    report.retired_wake_fault = Some(fault.clone());
                    report.errors.push(fault);
                    return report;
                }
            }
        }
        match crate::routes::projects::coordinator_conversation_id(routes, user_id, project_path)
            .await
        {
            Some(conversation_id) => {
                // The execution owner uses the intent identity for the Turn.
                // Push and SSE tell the browser about the accepted Turn.
                let key = format!(
                    "dag-wake:{}",
                    sha256_hex(
                        format!("{user_id}\0{project_path}\0{}", wake_marker_key(&signal))
                            .as_bytes(),
                    )
                );
                let brief = format!(
                    "Project dispatch recorded {reason}. Read the committed topology board and act on its evidence."
                );
                let Some(port) = port else {
                    report.has_retryable_errors = true;
                    report
                        .errors
                        .push("dispatch_effect_port_unavailable: coordinator wake".into());
                    record_coordinator_wake_attempt(
                        routes,
                        user_id,
                        project_path,
                        &conversation_id,
                        &key,
                        "error",
                        &reason,
                        Some("dispatch_effect_port_unavailable"),
                    );
                    return report;
                };
                let target = conversation_id.clone();
                let project = project_path.to_owned();
                let key_for_log = key.clone();
                match crate::spawn_blocking(move || {
                    port.wake_coordinator(user_id, &project, &target, &key, &brief)
                })
                .await
                {
                    Ok(Ok(outcome)) => {
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            project_path,
                            &conversation_id,
                            &key_for_log,
                            outcome.as_str(),
                            &reason,
                            None,
                        );
                        routes.notify_conv_changed(user_id, &conversation_id, None, false);
                        report.wake = Some(reason);
                        report.wake_target = Some(conversation_id);
                    }
                    Ok(Err(error)) => {
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            project_path,
                            &conversation_id,
                            &key_for_log,
                            "error",
                            &reason,
                            Some(&error),
                        );
                        if is_permanent_coordinator_wake_error(&error) {
                            let fault = format!("coordinator wake (retired): {error}");
                            eprintln!(
                                "tofu-front-host: retiring permanently invalid coordinator_wake for {project_path} ({conversation_id}): {error}"
                            );
                            report.retired_wake_fault = Some(fault.clone());
                            report.errors.push(fault);
                        } else {
                            report.has_retryable_errors = true;
                            report.errors.push(format!("coordinator wake: {error}"));
                        }
                    }
                    Err(error) => {
                        let message = format!("coordinator wake task: {error}");
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            project_path,
                            &conversation_id,
                            &key_for_log,
                            "error",
                            &reason,
                            Some(&message),
                        );
                        report.has_retryable_errors = true;
                        report.errors.push(message);
                    }
                }
            }
            None => {
                // An unbound project has no L1 conversation to wake; the durable
                // terminal state stays readable from the topology board.
                report.wake = Some(reason);
            }
        }
    }
    report
}

// ── Per-(owner, project) serialized coalescing mutation coordinator ────────

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ProjectQueueKey {
    routes_addr: usize,
    user_id: i64,
    project_path: String,
}

fn project_queue_key(routes: &NativeRoutes, user_id: i64, project_path: &str) -> ProjectQueueKey {
    ProjectQueueKey {
        routes_addr: std::ptr::from_ref(routes) as usize,
        user_id,
        project_path: project_path.to_owned(),
    }
}

enum FollowerStep {
    Apply {
        working: Arc<StdMutex<DispatchSnapshot>>,
        batch_effects: Arc<StdMutex<Vec<TransitionEffects>>>,
        ack: tokio::sync::oneshot::Sender<bool>,
    },
    Committed(Box<DispatchSnapshot>),
    Failed(DispatchError),
    RetryQueue,
}

struct FollowerTicket {
    step_tx: tokio::sync::mpsc::UnboundedSender<FollowerStep>,
}

enum TurnGrant {
    Lead,
    Join(tokio::sync::mpsc::UnboundedReceiver<FollowerStep>),
}

enum WaiterEntry {
    Coalesceable {
        wake: tokio::sync::oneshot::Sender<TurnGrant>,
    },
    Exclusive {
        wake: tokio::sync::oneshot::Sender<()>,
    },
}

#[derive(Default)]
struct ProjectQueue {
    active: bool,
    accepting_followers: bool,
    current_batch_followers: Vec<FollowerTicket>,
    waiters: VecDeque<WaiterEntry>,
}

fn project_queues() -> &'static StdMutex<HashMap<ProjectQueueKey, ProjectQueue>> {
    static QUEUES: OnceLock<StdMutex<HashMap<ProjectQueueKey, ProjectQueue>>> = OnceLock::new();
    QUEUES.get_or_init(|| StdMutex::new(HashMap::new()))
}

struct LeaderGuard {
    key: ProjectQueueKey,
    active: bool,
    followers: Vec<FollowerTicket>,
    commit_started: bool,
}

impl LeaderGuard {
    fn new(key: ProjectQueueKey) -> Self {
        Self {
            key,
            active: true,
            followers: Vec::new(),
            commit_started: false,
        }
    }

    fn close_admission(&mut self) {
        let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(queue) = map.get_mut(&self.key) {
            queue.accepting_followers = false;
            self.followers.append(&mut queue.current_batch_followers);
        }
    }

    fn broadcast_committed(&mut self, snapshot: &DispatchSnapshot) {
        for follower in self.followers.drain(..) {
            let _ = follower
                .step_tx
                .send(FollowerStep::Committed(Box::new(snapshot.clone())));
        }
    }

    fn broadcast_failed(&mut self, error: &DispatchError) {
        for follower in self.followers.drain(..) {
            let _ = follower.step_tx.send(FollowerStep::Failed(error.clone()));
        }
    }
}

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let orphaned = {
            let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
            let mut orphaned = std::mem::take(&mut self.followers);
            if let Some(queue) = map.get_mut(&self.key) {
                queue.accepting_followers = false;
                orphaned.append(&mut queue.current_batch_followers);
                handoff_next_turn(queue);
                if !queue.active
                    && queue.waiters.is_empty()
                    && queue.current_batch_followers.is_empty()
                {
                    map.remove(&self.key);
                }
            }
            orphaned
        };
        for follower in orphaned {
            let step = if self.commit_started {
                FollowerStep::Failed(DispatchError::Conflict(
                    "Concurrent project dispatch commit interrupted".into(),
                ))
            } else {
                FollowerStep::RetryQueue
            };
            let _ = follower.step_tx.send(step);
        }
    }
}

struct ExclusiveGuard {
    key: ProjectQueueKey,
}

impl Drop for ExclusiveGuard {
    fn drop(&mut self) {
        let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(queue) = map.get_mut(&self.key) {
            queue.accepting_followers = false;
            handoff_next_turn(queue);
            if !queue.active && queue.waiters.is_empty() && queue.current_batch_followers.is_empty()
            {
                map.remove(&self.key);
            }
        }
    }
}

/// Hand off ownership of `queue` to the next live waiter in strict FIFO order.
/// When the next live waiter is coalesceable, immediately coalesce all
/// consecutive waiting coalesceable callers behind it into the same batch.
fn handoff_next_turn(queue: &mut ProjectQueue) {
    while let Some(waiter) = queue.waiters.pop_front() {
        match waiter {
            WaiterEntry::Exclusive { wake } => {
                if wake.send(()).is_ok() {
                    queue.active = true;
                    queue.accepting_followers = false;
                    return;
                }
            }
            WaiterEntry::Coalesceable { wake } => {
                if wake.send(TurnGrant::Lead).is_ok() {
                    queue.active = true;
                    queue.accepting_followers = true;
                    while matches!(
                        queue.waiters.front(),
                        Some(WaiterEntry::Coalesceable { .. })
                    ) {
                        let Some(WaiterEntry::Coalesceable { wake: peer_wake }) =
                            queue.waiters.pop_front()
                        else {
                            break;
                        };
                        let (step_tx, step_rx) = tokio::sync::mpsc::unbounded_channel();
                        if peer_wake.send(TurnGrant::Join(step_rx)).is_ok() {
                            queue
                                .current_batch_followers
                                .push(FollowerTicket { step_tx });
                        }
                    }
                    return;
                }
            }
        }
    }
    queue.active = false;
    queue.accepting_followers = false;
}

enum CoalesceRole {
    Leader(LeaderGuard),
    Follower(tokio::sync::mpsc::UnboundedReceiver<FollowerStep>),
}

async fn enter_coalesceable(key: ProjectQueueKey) -> CoalesceRole {
    loop {
        let pending_rx = {
            let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
            let queue = map.entry(key.clone()).or_default();
            if !queue.active {
                queue.active = true;
                queue.accepting_followers = true;
                return CoalesceRole::Leader(LeaderGuard::new(key));
            }
            if queue.accepting_followers {
                let (step_tx, step_rx) = tokio::sync::mpsc::unbounded_channel();
                queue
                    .current_batch_followers
                    .push(FollowerTicket { step_tx });
                return CoalesceRole::Follower(step_rx);
            }
            let (wake_tx, wake_rx) = tokio::sync::oneshot::channel();
            queue
                .waiters
                .push_back(WaiterEntry::Coalesceable { wake: wake_tx });
            wake_rx
        };
        match pending_rx.await {
            Ok(TurnGrant::Lead) => return CoalesceRole::Leader(LeaderGuard::new(key)),
            Ok(TurnGrant::Join(step_rx)) => return CoalesceRole::Follower(step_rx),
            Err(_) => continue,
        }
    }
}

async fn enter_exclusive(key: ProjectQueueKey) -> ExclusiveGuard {
    loop {
        let pending_rx = {
            let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
            let queue = map.entry(key.clone()).or_default();
            if !queue.active {
                queue.active = true;
                queue.accepting_followers = false;
                return ExclusiveGuard { key };
            }
            let (wake_tx, wake_rx) = tokio::sync::oneshot::channel();
            queue
                .waiters
                .push_back(WaiterEntry::Exclusive { wake: wake_tx });
            wake_rx
        };
        if pending_rx.await.is_ok() {
            return ExclusiveGuard { key };
        }
    }
}

/// Apply one transition synchronously against the shared batch working snapshot.
/// On error, leaves `working` untouched so sibling mutations in the same
/// coalesced batch proceed cleanly without cross-caller contamination.
fn apply_one_transition<F, T>(
    user_id: i64,
    working: &StdMutex<DispatchSnapshot>,
    batch_effects: &StdMutex<Vec<TransitionEffects>>,
    transition: &mut F,
) -> Result<(T, TransitionEffects), DispatchError>
where
    F: FnMut(&mut DispatchSnapshot) -> Result<(T, TransitionEffects), DispatchError>,
{
    let mut snapshot_guard = working.lock().unwrap_or_else(|e| e.into_inner());
    let mut candidate = snapshot_guard.clone();
    let (outcome, mut effects) = transition(&mut candidate)?;
    runtime::bind_worker_attempts(&mut candidate, &effects, user_id)?;
    if let Some(signal) = &effects.coordinator_wake {
        let marker = wake_marker_key(signal);
        let already_delivered = candidate
            .head_state
            .get(WAKE_MARKER_KEY)
            .and_then(Value::as_str)
            .is_some_and(|last| last == marker)
            || candidate
                .head_state
                .get(DELIVERED_WAKES_KEY)
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    list.iter()
                        .any(|entry| entry.as_str() == Some(marker.as_str()))
                });
        if already_delivered {
            // The durable marker proves this exact wake was delivered by an
            // earlier successful commit or an earlier caller in this batch.
            effects.coordinator_wake = None;
        } else {
            let mut delivered: Vec<Value> = candidate
                .head_state
                .get(DELIVERED_WAKES_KEY)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            delivered.push(Value::String(marker.clone()));
            candidate
                .head_state
                .insert(DELIVERED_WAKES_KEY.to_owned(), Value::Array(delivered));
            candidate
                .head_state
                .insert(WAKE_MARKER_KEY.to_owned(), Value::String(marker));
        }
    }
    *snapshot_guard = candidate;
    if !effects.spawn_commands.is_empty()
        || !effects.abort_commands.is_empty()
        || effects.coordinator_wake.is_some()
    {
        batch_effects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(effects.clone());
    }
    Ok((outcome, effects))
}

async fn commit_with_cas_inner<F, T>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    mut transition: F,
    command_id: Option<String>,
) -> Result<(T, DispatchSnapshot, TransitionEffects), DispatchError>
where
    F: FnMut(&mut DispatchSnapshot) -> Result<(T, TransitionEffects), DispatchError>,
{
    let key = project_queue_key(routes, user_id, project_path);
    'outer: loop {
        // Explicit idempotency command_ids require their own single-caller receipt
        // and serialize cleanly without coalescing; all other mutations coalesce
        // across concurrent in-process callers into one atomic head commit.
        let mut guard = if command_id.is_some() {
            let exclusive = enter_exclusive(key.clone()).await;
            let mut g = LeaderGuard::new(key.clone());
            // Transfer turn ownership from ExclusiveGuard to LeaderGuard cleanly.
            std::mem::forget(exclusive);
            g.active = true;
            g
        } else {
            match enter_coalesceable(key.clone()).await {
                CoalesceRole::Leader(guard) => guard,
                CoalesceRole::Follower(mut step_rx) => {
                    let mut last_outcome: Option<(T, TransitionEffects)> = None;
                    while let Some(step) = step_rx.recv().await {
                        match step {
                            FollowerStep::Apply {
                                working,
                                batch_effects,
                                ack,
                            } => {
                                // Sending the acknowledgement can immediately wake a
                                // leader on another thread. Release both shared owners
                                // before sending, including on rejection or unwind.
                                let applied = {
                                    let snapshot = working;
                                    let effects = batch_effects;
                                    apply_one_transition(
                                        user_id,
                                        &snapshot,
                                        &effects,
                                        &mut transition,
                                    )
                                };
                                match applied {
                                    Ok(pair) => {
                                        last_outcome = Some(pair);
                                        let _ = ack.send(true);
                                    }
                                    Err(err) => {
                                        let _ = ack.send(false);
                                        return Err(err);
                                    }
                                }
                            }
                            FollowerStep::Committed(committed_snapshot) => {
                                let (outcome, effects) = last_outcome
                                    .expect("coalesced follower applied transition before commit");
                                return Ok((outcome, *committed_snapshot, effects));
                            }
                            FollowerStep::Failed(err) => return Err(err),
                            FollowerStep::RetryQueue => continue 'outer,
                        }
                    }
                    // Leader exited before completing the batch; re-enter cleanly.
                    continue 'outer;
                }
            }
        };

        let mut snapshot = match load_snapshot(routes, user_id, project_path).await {
            Ok(snap) => snap,
            Err(err) => {
                guard.close_admission();
                guard.broadcast_failed(&err);
                return Err(err);
            }
        };
        guard.close_admission();

        let mut attempt = 0usize;
        let mut stalled_conflicts = 0usize;
        loop {
            attempt += 1;
            let working = Arc::new(StdMutex::new(snapshot.clone()));
            let batch_effects = Arc::new(StdMutex::new(Vec::new()));

            let leader_result =
                apply_one_transition(user_id, &working, &batch_effects, &mut transition);

            let mut active_followers = Vec::with_capacity(guard.followers.len());
            for follower in guard.followers.drain(..) {
                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                if follower
                    .step_tx
                    .send(FollowerStep::Apply {
                        working: Arc::clone(&working),
                        batch_effects: Arc::clone(&batch_effects),
                        ack: ack_tx,
                    })
                    .is_ok()
                {
                    if let Ok(true) = ack_rx.await {
                        active_followers.push(follower);
                    }
                }
            }
            guard.followers = active_followers;

            if guard.followers.is_empty() {
                if let Err(err) = leader_result {
                    return Err(err);
                }
            }

            let mut next = match Arc::try_unwrap(working) {
                Ok(mutex) => mutex.into_inner().unwrap_or_else(|e| e.into_inner()),
                Err(shared) => shared.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            };
            let collected_effects = match Arc::try_unwrap(batch_effects) {
                Ok(mutex) => mutex.into_inner().unwrap_or_else(|e| e.into_inner()),
                Err(shared) => {
                    std::mem::take(&mut *shared.lock().unwrap_or_else(|e| e.into_inner()))
                }
            };

            let build_changes = || -> Result<Vec<Value>, DispatchError> {
                let mut changes = collect_changes(
                    "task_nodes",
                    &snapshot.nodes,
                    &next.nodes,
                    &snapshot.node_versions,
                )?;
                changes.extend(collect_changes(
                    "decisions",
                    &snapshot.decisions,
                    &next.decisions,
                    &snapshot.decision_versions,
                )?);
                changes.extend(collect_changes(
                    "decision_memos",
                    &snapshot.memos,
                    &next.memos,
                    &snapshot.memo_versions,
                )?);
                changes.extend(collect_changes(
                    "scoped_directives",
                    &snapshot.directives,
                    &next.directives,
                    &snapshot.directive_versions,
                )?);
                Ok(changes)
            };

            let mut changes = match build_changes() {
                Ok(changes) => changes,
                Err(err) => {
                    guard.broadcast_failed(&err);
                    return Err(err);
                }
            };

            for eff in &collected_effects {
                if let Err(err) =
                    runtime::persist_effects(routes, user_id, project_path, &mut next, eff).await
                {
                    guard.broadcast_failed(&err);
                    return Err(err);
                }
            }
            runtime::refresh_liveness_index(&mut next);
            changes.extend(std::mem::take(&mut next.extra_changes));

            // No-op transitions (a sweep Tick with nothing to retire, a repeated
            // idempotent resolution) never publish a head revision: the durable
            // state is already exactly what the transition produced.
            if changes.is_empty()
                && !snapshot.head_value.is_null()
                && next.head_state == snapshot.head_state
            {
                guard.broadcast_committed(&next);
                drop(guard);
                let (outcome, effects) = leader_result?;
                return Ok((outcome, next, effects));
            }

            let mut payload = owner_payload(user_id, project_path);
            payload.insert(
                "expected_revision".to_owned(),
                Value::from(snapshot.head_revision),
            );
            payload.insert("head".to_owned(), json!(next.head_state));
            payload.insert("changes".to_owned(), Value::Array(changes));

            guard.commit_started = true;
            match routes
                .command(
                    "project.dispatch.commit",
                    payload,
                    command_id.clone().map(|id| format!("{id}:{attempt}")),
                )
                .await
            {
                Ok(_) => {
                    guard.broadcast_committed(&next);
                    drop(guard);
                    let (outcome, effects) = leader_result?;
                    return Ok((outcome, next, effects));
                }
                Err(error) if error.code == "database_conflict" => {
                    guard.commit_started = false;
                    let reloaded = match load_snapshot(routes, user_id, project_path).await {
                        Ok(snap) => snap,
                        Err(load_err) => {
                            guard.broadcast_failed(&load_err);
                            return Err(load_err);
                        }
                    };
                    if reloaded.head_revision > snapshot.head_revision {
                        // Another process genuinely advanced the head: reset
                        // stalled counter and re-apply cleanly without sleeping.
                        stalled_conflicts = 0;
                    } else {
                        stalled_conflicts += 1;
                        if stalled_conflicts >= MAX_HEAD_CAS_RETRIES {
                            let conflict = DispatchError::Conflict(format!(
                                "Head CAS did not converge after {MAX_HEAD_CAS_RETRIES} attempts: {}",
                                error.message
                            ));
                            guard.broadcast_failed(&conflict);
                            return Err(conflict);
                        }
                    }
                    snapshot = reloaded;
                }
                Err(error) => {
                    let storage_err = DispatchError::Storage(error);
                    guard.broadcast_failed(&storage_err);
                    return Err(storage_err);
                }
            }
        }
    }
}

/// Read → in-memory transition → single head-CAS commit, retried on a
/// concurrent head or document version change. Effects are returned to the
/// caller and must be applied only after this function succeeds.
pub async fn commit_dag_transition_with_cas<F, T>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    mut transition: F,
    command_id: Option<String>,
) -> Result<(T, DispatchSnapshot), DispatchError>
where
    F: FnMut(&mut DispatchSnapshot) -> Result<T, DispatchError>,
{
    let (outcome, snapshot, _effects) = commit_with_cas_inner(
        routes,
        user_id,
        project_path,
        |snapshot| {
            let outcome = transition(snapshot)?;
            Ok((
                outcome,
                TransitionEffects {
                    spawn_commands: Vec::new(),
                    abort_commands: Vec::new(),
                    coordinator_wake: None,
                },
            ))
        },
        command_id,
    )
    .await?;
    Ok((outcome, snapshot))
}

/// The production transition: commit first, then execute the effects through
/// the composed port. A commit failure (including an exhausted CAS retry loop)
/// returns before any effect is touched.
pub async fn commit_dag_transition_with_effects<F, T>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    port: Option<Arc<dyn DispatchEffectPort>>,
    transition: F,
    command_id: Option<String>,
) -> Result<(T, DispatchSnapshot, EffectReport), DispatchError>
where
    F: FnMut(&mut DispatchSnapshot) -> Result<(T, TransitionEffects), DispatchError>,
{
    let (outcome, snapshot, _) =
        commit_with_cas_inner(routes, user_id, project_path, transition, command_id).await?;
    let report = runtime::replay_effects(routes, port, user_id, project_path, &snapshot).await;
    Ok((outcome, snapshot, report))
}

/// Publish one compiled DAG revision: the append-only
/// `dag_revisions` record (`rev:{dag_revision:08}`) and the head's active
/// pointer move in the same head-CAS commit. The caller is the compile/reconcile
/// owner (the resident harness); the permutation of node documents is written by
/// the same caller through [`commit_dag_transition_with_cas`].
pub async fn publish_dag_revision(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    dag_revision: u64,
    node_ids: &[String],
    max_parallel_slots: usize,
    source_directive_id: Option<&str>,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let revision_id = format!("rev:{dag_revision:08}");
    let _turn = enter_exclusive(project_queue_key(routes, user_id, project_path)).await;
    let mut stalled_conflicts = 0usize;
    let mut last_conflict_head_rev: Option<i64> = None;
    loop {
        let snapshot = load_snapshot(routes, user_id, project_path).await?;
        if let Some(prev_rev) = last_conflict_head_rev.take() {
            if snapshot.head_revision > prev_rev {
                stalled_conflicts = 0;
            } else {
                stalled_conflicts += 1;
                if stalled_conflicts >= MAX_HEAD_CAS_RETRIES {
                    return Err(DispatchError::Conflict(format!(
                        "DAG revision CAS did not converge after {MAX_HEAD_CAS_RETRIES} attempts"
                    )));
                }
            }
        }
        let existing =
            read_document(routes, user_id, project_path, "dag_revisions", &revision_id).await?;
        let expected_version = existing.as_ref().map(|(version, _)| *version).unwrap_or(0);

        let mut next = snapshot.clone();
        next.set_dag_head_with_nodes(dag_revision, max_parallel_slots, node_ids.to_vec(), now_ms);
        let record = json!({
            "revision": dag_revision,
            "projectPath": project_path,
            "nodeIds": node_ids,
            "maxParallelSlots": max_parallel_slots,
            "sourceDirectiveId": source_directive_id,
            "compiledAtMs": now_ms,
        });
        // A revision is immutable once published: an identical republish is an
        // idempotent no-op, a different payload under the same number is a
        // caller bug, never an overwrite.
        if let Some((_, existing_value)) = &existing {
            let same_identity = [
                "revision",
                "projectPath",
                "nodeIds",
                "maxParallelSlots",
                "sourceDirectiveId",
            ]
            .iter()
            .all(|key| existing_value.get(*key) == record.get(*key));
            if same_identity {
                return Ok(json!({
                    "revision": dag_revision,
                    "revisionId": revision_id,
                    "projectPath": project_path,
                    "headRevision": snapshot.head_revision,
                    "replayed": true,
                }));
            }
            return Err(DispatchError::Conflict(format!(
                "DAG revision {dag_revision} is already published with different content"
            )));
        }
        let mut payload_changes = vec![doc_change(
            "dag_revisions",
            &revision_id,
            expected_version,
            record,
        )?];
        let mut payload = owner_payload(user_id, project_path);
        payload.insert(
            "expected_revision".to_owned(),
            Value::from(snapshot.head_revision),
        );
        payload.insert("head".to_owned(), json!(next.head_state));
        payload.insert(
            "changes".to_owned(),
            Value::Array(std::mem::take(&mut payload_changes)),
        );
        match routes
            .command("project.dispatch.commit", payload, None)
            .await
        {
            Ok(_) => {
                return Ok(json!({
                    "revision": dag_revision,
                    "revisionId": revision_id,
                    "projectPath": project_path,
                    "headRevision": snapshot.head_revision + 1,
                }));
            }
            Err(error) if error.code == "database_conflict" => {
                last_conflict_head_rev = Some(snapshot.head_revision);
                continue;
            }
            Err(error) => return Err(DispatchError::Storage(error)),
        }
    }
}

// ── Projections ────────────────────────────────────────────────────────────

fn terminal_node_ids(nodes: &BTreeMap<String, DagTaskNode>) -> BTreeSet<String> {
    nodes
        .values()
        .filter(|node| node.state.is_terminal())
        .map(|node| node.node_id.clone())
        .collect()
}

/// Deterministic fingerprint of the project's durable execution context. L1
/// proposals bind their redline card to this value; the sweeper invalidates a
/// card when the fingerprint no longer matches (nodes added/removed/spec-
/// changed or the active directive set changed).
pub fn project_context_sha256(snapshot: &DispatchSnapshot) -> String {
    compute_project_context_sha256(snapshot.dag_revision, &snapshot.nodes)
}

/// Live redline cards for the Studio inbox. A card is live only while it is
/// `PendingOwner`, unexpired, still on the current DAG revision, still bound to
/// the current context fingerprint, and its node is not terminal. This is a
/// read-time projection of the same rules the sweeper persists, so the UI
/// never renders a zombie question between ticks.
pub fn live_redline_decisions(
    snapshot: &DispatchSnapshot,
    now_ms: i64,
) -> Vec<StoredRedlineDecision> {
    let terminals = terminal_node_ids(&snapshot.nodes);
    let context = project_context_sha256(snapshot);
    pending_owner_decisions(&snapshot.decisions, now_ms)
        .into_iter()
        .filter(|decision| decision.expected_dag_revision == snapshot.dag_revision)
        .filter(|decision| decision.context_sha256 == context)
        // A retired node (including one cancelled by a revoked directive) has
        // no live branch to decide any more.
        .filter(|decision| snapshot.nodes.contains_key(&decision.task_node_id))
        .filter(|decision| !terminals.contains(&decision.task_node_id))
        .cloned()
        .collect()
}

fn project_liveness_context(snapshot: &DispatchSnapshot) -> ProjectLivenessContext {
    // Directive revocation is expressed per node: the revoke commit cancels
    // the directive's nodes in the same transaction, so the node-terminal rule
    // retires exactly those cards. A project-wide "some directive was revoked"
    // flag would over-invalidate unrelated cards.
    ProjectLivenessContext {
        current_dag_revision: snapshot.dag_revision,
        context_sha256: project_context_sha256(snapshot),
        revoked_current_directive: false,
        terminal_node_ids: terminal_node_ids(&snapshot.nodes),
    }
}

fn board_value(snapshot: &DispatchSnapshot) -> Value {
    let active = snapshot.active_nodes();
    let slots = if snapshot.max_parallel_slots == 0 {
        active.len().max(1)
    } else {
        snapshot.max_parallel_slots
    };
    let board = build_topology_board_snapshot(snapshot.dag_revision, &active, slots);
    serde_json::to_value(&board).unwrap_or(Value::Null)
}

/// `GET /api/v4/projects/topology-board`.
pub async fn topology_board(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let snapshot = load_snapshot(routes, user_id, project_path).await?;
    let mut recent: Vec<&ScopedDirective> = snapshot.directives.values().collect();
    recent.sort_by(|left, right| {
        right
            .created_at_ms
            .cmp(&left.created_at_ms)
            .then_with(|| left.directive_id.cmp(&right.directive_id))
    });
    let recent: Vec<&ScopedDirective> = recent
        .into_iter()
        .filter(|directive| directive.revoked_at_ms.is_none())
        .take(RECENT_DIRECTIVE_ROWS)
        .collect();
    let active_memos: Vec<&OptimisticDecisionMemo> = snapshot
        .memos
        .values()
        .filter(|memo| {
            matches!(
                memo.status,
                tofu_channels_router::router::decision_gate::MemoStatus::ActiveDefaultApplied
            )
        })
        .collect();
    Ok(json!({
        "topology": board_value(&snapshot),
        "activeRedlineInbox": live_redline_decisions(&snapshot, now_ms),
        "optimisticMemos": active_memos,
        "recentDirectives": recent,
        "projectPath": project_path,
        "dagRevision": snapshot.dag_revision,
        "contextSha256": project_context_sha256(&snapshot),
    }))
}

// ── Owner mutations ────────────────────────────────────────────────────────

fn resolution_for_option(
    decision: &StoredRedlineDecision,
    chosen_option_id: &str,
) -> Result<RedlineNodeResolution, DispatchError> {
    let option = decision
        .options
        .iter()
        .find(|option| option.option_id == chosen_option_id)
        .ok_or_else(|| {
            DispatchError::Invalid(format!(
                "Option '{chosen_option_id}' is not valid for decision '{}'",
                decision.decision_id
            ))
        })?;
    Ok(RedlineNodeResolution::ProceedWithOption {
        chosen_label: option.label.clone(),
    })
}

/// `POST /api/v4/projects/decisions/{decision_id}/resolve`.
pub async fn resolve_decision(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    decision_id: &str,
    chosen_option_id: &str,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let Some(port) = port else {
        return Err(DispatchError::Unavailable(
            "dispatch_effect_port_unavailable: resolving a redline resumes DAG workers, which              needs the resident execution owner"
                .to_owned(),
        ));
    };
    let decision_id = decision_id.to_owned();
    let chosen = chosen_option_id.to_owned();
    let (decision, snapshot, effect_report) = commit_dag_transition_with_effects(
        routes,
        user_id,
        project_path,
        Some(port),
        |snapshot| {
            if snapshot.decisions.contains_key(&decision_id)
                && !live_redline_decisions(snapshot, now_ms)
                    .iter()
                    .any(|card| card.decision_id == decision_id)
            {
                return Err(DispatchError::Conflict(
                    "The decision is no longer live in this project revision".into(),
                ));
            }
            let decision =
                resolve_redline_by_owner(&mut snapshot.decisions, &decision_id, &chosen, now_ms)
                    .map_err(|error| {
                        if error.contains("not found") {
                            DispatchError::NotFound(error)
                        } else if error.contains("no longer pending") || error.contains("expired") {
                            DispatchError::Conflict(error)
                        } else {
                            DispatchError::Invalid(error)
                        }
                    })?;
            let resolution = resolution_for_option(&decision, &chosen)?;
            let slots = usize::MAX;
            let effects = apply_redline_resolution_to_dag(
                project_path,
                snapshot.dag_revision,
                &mut snapshot.nodes,
                &decision.task_node_id,
                resolution,
                slots,
                now_ms,
            )
            .map_err(|error| DispatchError::Invalid(format!("DAG resolution failed: {error}")))?;
            Ok((decision, effects))
        },
        None,
    )
    .await?;
    Ok(json!({
        "decision": decision,
        "effects": effect_report.to_json(),
        "topology": board_value(&snapshot),
        "projectPath": project_path,
    }))
}

/// `POST /api/v4/projects/memos/{memo_id}/rework`.
pub async fn rework_memo(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    memo_id: &str,
    chosen_option_id: &str,
    source_router_conv_id: String,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let memo_id = memo_id.to_owned();
    let chosen = chosen_option_id.to_owned();
    let (directive, snapshot, _effect_report) = commit_dag_transition_with_effects(
        routes,
        user_id,
        project_path,
        port,
        |snapshot| {
            if !lifecycle_from_state(&snapshot.head_state)?.admits_new_work() {
                return Err(DispatchError::Conflict(
                    "Restore project follow-up before requesting rework".into(),
                ));
            }
            let directive = trigger_optimistic_memo_rework(
                &mut snapshot.memos,
                &memo_id,
                &chosen,
                source_router_conv_id.clone(),
                now_ms,
            )
            .map_err(|error| {
                if error.contains("not found") {
                    DispatchError::NotFound(error)
                } else {
                    DispatchError::Conflict(error)
                }
            })?;
            snapshot
                .directives
                .insert(directive.directive_id.clone(), directive.clone());
            Ok((
                directive,
                TransitionEffects {
                    spawn_commands: Vec::new(),
                    abort_commands: Vec::new(),
                    coordinator_wake: None,
                },
            ))
        },
        None,
    )
    .await?;
    Ok(json!({
        "directive": directive,
        "memo": snapshot.memos.get(memo_id.as_str()),
        "projectPath": project_path,
    }))
}

/// `POST /api/v4/projects/directives/{directive_id}/revoke`.
pub async fn revoke_directive(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    directive_id: &str,
    reason: &str,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let Some(port) = port else {
        return Err(DispatchError::Unavailable(
            "dispatch_effect_port_unavailable: revoking a directive cancels and re-pumps its              nodes, which needs the resident execution owner"
                .to_owned(),
        ));
    };
    let directive_id = directive_id.to_owned();
    let reason = reason.to_owned();
    let (receipt, snapshot, effect_report) = commit_dag_transition_with_effects(
        routes,
        user_id,
        project_path,
        Some(port),
        |snapshot| {
            let directive = snapshot.directives.get_mut(&directive_id).ok_or_else(|| {
                DispatchError::NotFound(format!("Directive '{directive_id}' not found in project"))
            })?;
            let receipt = mark_directive_revoked(directive, &reason, now_ms)
                .map_err(DispatchError::Invalid)?;
            let slots = usize::MAX;
            let effects = cancel_directive_subtree(
                project_path,
                snapshot.dag_revision,
                &mut snapshot.nodes,
                &directive_id,
                &reason,
                slots,
                now_ms,
            );
            Ok((receipt, effects))
        },
        None,
    )
    .await?;
    Ok(json!({
        "receipt": receipt,
        "effects": effect_report.to_json(),
        "directive": snapshot.directives.get(directive_id.as_str()),
        "topology": board_value(&snapshot),
        "projectPath": project_path,
    }))
}

// ── Background sweep ───────────────────────────────────────────────────────

fn resolution_from_fallback(decision: &StoredRedlineDecision) -> RedlineNodeResolution {
    match &decision.timeout_fallback {
        TimeoutFallbackAction::SkipAsSafeNoop { fallback_note } => {
            RedlineNodeResolution::SkipAsSafeNoop {
                fallback_note: fallback_note.clone(),
            }
        }
        TimeoutFallbackAction::ApplyConservativeOption { option_id } => {
            let label = decision
                .options
                .iter()
                .find(|option| &option.option_id == option_id)
                .map(|option| option.label.clone())
                .unwrap_or_else(|| option_id.clone());
            RedlineNodeResolution::ProceedWithOption {
                chosen_label: label,
            }
        }
        TimeoutFallbackAction::CancelHighRiskBranch { reason } => {
            RedlineNodeResolution::CancelHighRiskBranch {
                reason: reason.clone(),
            }
        }
    }
}

async fn sweep_project(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<bool, DispatchError> {
    let Some(port) = port else {
        return Err(DispatchError::Unavailable(
            "dispatch_effect_port_unavailable: the DAG liveness sweep resumes workers, which              needs the resident execution owner"
                .to_owned(),
        ));
    };
    let snapshot = load_snapshot(routes, user_id, project_path).await?;
    let mut live = BTreeSet::new();
    for node in snapshot.active_nodes().into_values() {
        let TaskNodeState::Running {
            worker_conv_id,
            attempt_id,
            ..
        } = &node.state
        else {
            continue;
        };
        // Probe EVERY running node (not only expired leases) so split-process
        // workers running inside `tofu-engine serve` settle immediately upon
        // completion while `sweep_stalled_workers` still enforces lease expiry.
        let probe_port = Arc::clone(&port);
        let worker = worker_conv_id.clone();
        let probe = crate::spawn_blocking(move || probe_port.probe_worker(user_id, &worker))
            .await
            .map_err(|error| DispatchError::Unavailable(error.to_string()))?;
        match probe {
            Ok(WorkerProbe::Active) => {
                live.insert(attempt_id.clone());
            }
            Ok(WorkerProbe::Settled {
                success,
                detail,
                checkpoint_sha,
            }) => {
                let checkpoint_needed = !node.write_scopes.is_empty();
                let effective_success = success && (!checkpoint_needed || checkpoint_sha.is_some());
                let detail_msg = if success && checkpoint_needed && checkpoint_sha.is_none() {
                    "Recovered terminal Turn has no scoped checkpoint receipt"
                } else {
                    &detail
                };
                settle_dag_worker(
                    routes,
                    user_id,
                    project_path,
                    WorkerCompletion {
                        dag_revision: node.dag_revision,
                        node_id: &node.node_id,
                        conversation_id: worker_conv_id,
                        attempt_id,
                        success: effective_success,
                        checkpoint_sha,
                        detail: detail_msg,
                    },
                )
                .await?;
            }
            Ok(WorkerProbe::Stalled | WorkerProbe::Unknown) => {}
            Err(error) => {
                // Never exempt an expired-lease worker on probe failure: log and
                // let the lease sweeper evaluate its durable deadline.
                eprintln!(
                    "tofu-front-host: probe_worker failed for node {} ({worker_conv_id}): {error}",
                    node.node_id
                );
            }
        }
    }
    let (changed, _snapshot, _effect_report) = commit_dag_transition_with_effects(
        routes,
        user_id,
        project_path,
        Some(Arc::clone(&port)),
        |snapshot| {
            let context = project_liveness_context(snapshot);
            let mut contexts = BTreeMap::new();
            contexts.insert(project_path.to_owned(), context);
            let transitioned =
                sweep_stale_and_expired_decisions(&mut snapshot.decisions, &contexts, now_ms);
            let mut applied = 0usize;
            let mut fallback_spawns = Vec::new();
            for decision in &transitioned {
                if let DecisionLifecycleState::AutoResolvedOnTimeout { .. } = decision.state {
                    let slots = usize::MAX;
                    let mut active = snapshot.active_nodes();
                    if active
                        .get(&decision.task_node_id)
                        .is_some_and(|node| node.state.is_terminal())
                    {
                        // Settled nodes are absorbing (e.g., an earlier expired decision in
                        // the same sweep or an owner cancellation already settled this node).
                        applied += 1;
                        continue;
                    }
                    let effects = apply_redline_resolution_to_dag(
                        project_path,
                        snapshot.dag_revision,
                        &mut active,
                        &decision.task_node_id,
                        resolution_from_fallback(decision),
                        slots,
                        now_ms,
                    )
                    .map_err(|error| {
                        DispatchError::Invalid(format!("timeout fallback failed: {error}"))
                    })?;
                    snapshot.nodes.extend(active);
                    fallback_spawns.extend(effects.spawn_commands);
                    applied += 1;
                }
            }
            let before = snapshot.active_nodes();
            let mut active = before.clone();
            // Renew the durable lease of every attempt the execution owner still
            // reports live, and record the forward progress it proves. The lease
            // used to advance only on a tool step, so a worker that thought,
            // generated, or wrote a long report for longer than the three-minute
            // TTL lost its lease mid-work and was aborted with an empty answer.
            // Executor liveness (a streamed step, the durable worker-job
            // heartbeat, or a live-turn probe) renews the lease, but only real
            // output moves the progress fingerprint: a wedged turn keeps its
            // claim healthy through `HeartbeatGuard` while producing nothing.
            let progressing: Vec<(String, String)> = active
                .values()
                .filter_map(|node| match &node.state {
                    TaskNodeState::Running {
                        attempt_id,
                        worker_conv_id,
                        ..
                    } if live.contains(attempt_id) => {
                        Some((node.node_id.clone(), worker_conv_id.clone()))
                    }
                    _ => None,
                })
                .collect();
            for (node_id, conversation_id) in progressing {
                let assistant_units = port
                    .worker_progress(user_id, &conversation_id)
                    .map_or(0, |progress| progress.assistant_units);
                if let Err(error) =
                    record_worker_progress(&mut active, &node_id, assistant_units, now_ms)
                {
                    eprintln!(
                        "tofu-front-host: lease renewal failed for node {node_id}: {error}"
                    );
                }
            }
            let mut eligible: BTreeMap<String, DagTaskNode> = active
                .iter()
                .filter(|(_, node)| {
                    // A live durable claim exempts the node from the lease
                    // deadline, but never from the no-progress budget: that is
                    // the one death mode a healthy heartbeat cannot hide.
                    !matches!(&node.state, TaskNodeState::Running { attempt_id, .. } if live.contains(attempt_id))
                        || worker_exceeded_no_progress_budget(node, now_ms)
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let stalled = sweep_stalled_workers(&mut eligible, now_ms);
            active.extend(eligible);
            if !stalled.permanently_failed_node_ids.is_empty()
                || !stalled.requeued_node_ids.is_empty()
            {
                refresh_dependency_blockers(&mut active);
            }
            let mut abort_commands = Vec::new();
            for conversation_id in &stalled.abort_conv_ids {
                if let Some(node) = before.values().find(|node| {
                    matches!(
                        &node.state,
                        TaskNodeState::Running { worker_conv_id, .. }
                            | TaskNodeState::Verifying { worker_conv_id, .. }
                            if worker_conv_id == conversation_id
                    )
                }) {
                    let reason = if stalled.no_progress_node_ids.contains(&node.node_id) {
                        format!(
                            "Worker made no forward progress for {}s while its claim stayed live; watchdog recovered the node",
                            WORKER_NO_PROGRESS_BUDGET_MS / 1000
                        )
                    } else {
                        "Worker lease or verification stalled; watchdog recovered the node"
                            .to_owned()
                    };
                    abort_commands.push(AbortWorkerCommand {
                        node_id: node.node_id.clone(),
                        worker_conv_id: conversation_id.clone(),
                        reason,
                    });
                }
            }
            let changed = !transitioned.is_empty()
                || applied > 0
                || !stalled.requeued_node_ids.is_empty()
                || !stalled.permanently_failed_node_ids.is_empty();
            let slots = usize::MAX;
            fallback_spawns.extend(pump_ready_frontier(project_path, &mut active, slots, now_ms));
            snapshot.nodes.extend(active.clone());
            let spawn_commands = fallback_spawns;
            let coordinator_wake = if !stalled.permanently_failed_node_ids.is_empty() {
                let joined = stalled.permanently_failed_node_ids.join(",");
                let summary = if stalled.permanently_failed_node_ids.len() == 1 {
                    "Worker lease stalled and exhausted its retries".to_owned()
                } else {
                    format!(
                        "Multiple stalled nodes exhausted retries: {}",
                        stalled.permanently_failed_node_ids.join(", ")
                    )
                };
                Some(CoordinatorWakeSignal::NodeExhaustedRetries {
                    dag_revision: snapshot.dag_revision,
                    failed_node_id: joined,
                    error_summary: summary,
                })
            } else if changed {
                evaluate_coordinator_wake_if_settled(snapshot.dag_revision, &active)
            } else {
                None
            };
            Ok((
                changed,
                TransitionEffects {
                    spawn_commands,
                    abort_commands,
                    coordinator_wake,
                },
            ))
        },
        None,
    )
    .await?;
    Ok(changed)
}

/// Sweep every owned project that has a published DAG head. Returns the number
/// of projects whose durable state changed.
pub async fn sweep_active_projects(
    routes: &NativeRoutes,
    user_id: i64,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<usize, DispatchError> {
    let mut projects = Vec::new();
    let mut after_key = String::new();
    loop {
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(user_id));
        payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        payload.insert("limit".to_owned(), Value::from(PAGE_ROWS as i64));
        let page = routes.query("project.dispatch.projects", payload).await?;
        let Some(entries) = page.as_array() else {
            return Err(DispatchError::Invalid(
                "Invalid project dispatch project page".into(),
            ));
        };
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            let path = entry
                .get("value")
                .and_then(Value::as_object)
                .and_then(|head| head.get("projectPath"))
                .and_then(Value::as_str);
            let has_dag = entry
                .get("value")
                .and_then(Value::as_object)
                .and_then(|head| head.get("state"))
                .and_then(Value::as_object)
                .and_then(|state| state.get(DAG_STATE_KEY))
                .is_some_and(|dag| dag["needsSweep"] != false);
            if let (Some(path), true) = (path, has_dag) {
                projects.push(path.to_owned());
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

    let mut changed = 0usize;
    for project_path in projects {
        match sweep_project(routes, user_id, &project_path, port.clone(), now_ms).await {
            Ok(true) => changed += 1,
            Ok(false) => {}
            Err(error) => {
                // Isolate per-project corruption/conflict so one bad project
                // never starves liveness sweeps for remaining projects.
                eprintln!(
                    "tofu-front-host: project dispatch sweep error for {project_path}: {}",
                    error.message()
                );
            }
        }
    }
    Ok(changed)
}

/// Claim and wake due built-in Router watchdog / portfolio cron tasks via the
/// native storage scheduler (`scheduler.task.claim_due`), closing the post-Python
/// scheduler execution gap.
pub(crate) async fn run_bounded_scheduler_shell(
    command: &str,
    cwd: &std::path::Path,
    timeout_secs: u64,
) -> (bool, String) {
    if let Some(rule) = tofu_project::dangerous_cmd::dangerous_command_rule(command) {
        return (
            false,
            format!("Refused dangerous scheduled command ({rule})"),
        );
    }
    let command = command.to_owned();
    let cwd = cwd.to_path_buf();
    let timeout = Duration::from_secs(timeout_secs.clamp(5, 300));
    let output = match crate::spawn_blocking(move || {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(std::process::Stdio::null());
        // Scrub sensitive server/credential environment variables before spawning.
        cmd.env_clear();
        for (k, v) in std::env::vars() {
            let upper = k.to_ascii_uppercase();
            let sensitive = upper.contains("SECRET")
                || upper.contains("TOKEN")
                || upper.contains("PASSWORD")
                || upper.contains("API_KEY")
                || upper.contains("PRIVATE_KEY")
                || upper.starts_with("TOFU_STORAGE_");
            if !sensitive {
                cmd.env(k, v);
            }
        }
        tofu_paper::build_runner::toolchain::run_command_bounded(
            &mut cmd,
            timeout,
            crate::MAX_NATIVE_JSON_BODY_BYTES,
            "project_dispatch_service::scheduler_shell",
        )
    })
    .await
    {
        Ok(res) => res,
        Err(error) => Err(std::io::Error::other(error)),
    };
    match output {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = if stderr.trim().is_empty() {
                stdout.trim().to_owned()
            } else if stdout.trim().is_empty() {
                stderr.trim().to_owned()
            } else {
                format!("{}\n{}", stdout.trim(), stderr.trim())
            };
            let truncated: String = combined.chars().take(4000).collect();
            let code = output.status.code().unwrap_or(-1);
            if output.status.success() {
                (
                    true,
                    if truncated.is_empty() {
                        "exit 0".to_owned()
                    } else {
                        truncated
                    },
                )
            } else {
                (
                    false,
                    if truncated.is_empty() {
                        format!("exit {code}")
                    } else {
                        format!("exit {code}: {truncated}")
                    },
                )
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            (false, format!("timed out after {timeout_secs}s"))
        }
        Err(error) => (false, format!("spawn failed: {error}")),
    }
}

async fn resolve_conversation_project_path(
    routes: &NativeRoutes,
    user_id: i64,
    conv_id: &str,
) -> Option<String> {
    let payload = Map::from_iter([
        ("user_id".to_owned(), Value::from(user_id)),
        ("conv_id".to_owned(), Value::String(conv_id.to_owned())),
        ("derive_messages".to_owned(), Value::Bool(false)),
    ]);
    let conv = routes.query("conversation.get", payload).await.ok()?;
    conv.pointer("/metadata/settings/projectPath")
        .or_else(|| conv.pointer("/settings/projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn task_command_cwd(routes: &NativeRoutes, task: &Value) -> std::path::PathBuf {
    let explicit = task
        .get("project_path")
        .or_else(|| task.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| task_creator_grant_project_path(task));
    if let Some(raw) = explicit {
        let candidate = std::path::PathBuf::from(raw);
        if candidate.is_dir() {
            return candidate;
        }
    }
    let root = routes.project_root();
    if root.is_dir() {
        return root;
    }
    let data = routes.data_dir();
    let _ = std::fs::create_dir_all(&data);
    data
}

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn scheduled_task_command_id(
    operation: &str,
    owner_user_id: i64,
    kind: &str,
    scope: &str,
    now_iso: &str,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert("operation".to_owned(), Value::String(operation.to_owned()));
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!("{kind}:{scope}:{now_iso}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("{kind}:{owner_user_id}:{digest}")
    };
    (payload_out, cmd_id)
}

async fn run_proactive_digest_task(
    routes: &NativeRoutes,
    user_id: i64,
    now_iso: &str,
    now_unix_ms: i64,
) -> (bool, String) {
    let owner_prefix = format!("{user_id}:");
    let raw_questions = record_list_all(
        routes,
        user_id,
        "router.proactive.questions.v1",
        &owner_prefix,
    )
    .await;
    let questions: Vec<Value> = raw_questions
        .into_iter()
        .filter_map(|row| row.get("value").cloned())
        .filter(|val| {
            let Some(obj) = val.as_object() else {
                return false;
            };
            let owner_ok = obj
                .get("owner")
                .or_else(|| obj.get("user_id"))
                .and_then(Value::as_i64)
                .is_none_or(|o| o == user_id);
            owner_ok && crate::routes::router::is_proactive_question_open(obj)
        })
        .collect();

    let raw_signals = record_list_all(routes, user_id, "watchdog.signals.v1", "sig:").await;
    let faults: Vec<Value> = raw_signals
        .into_iter()
        .filter_map(|row| row.get("value").cloned())
        .filter(|val| tofu_channels_router::router::watchdog::parse_fault_signal(val).is_some())
        .collect();

    let raw_opps = record_list_all(routes, user_id, "router.portfolio.opportunity.v1", "").await;
    let active_opps = raw_opps
        .iter()
        .filter_map(|row| row.get("value"))
        .filter(|val| {
            matches!(
                val.get("status").and_then(Value::as_str).unwrap_or("open"),
                "open" | "active" | "pending"
            )
        })
        .count();

    let raw_memories = record_list_all(routes, user_id, "owner_memory_v1", "").await;
    let memory_graduations: Vec<Value> = raw_memories
        .into_iter()
        .filter_map(|row| row.get("value").cloned())
        .filter(|val| {
            let enabled = val.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let active = val
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("active")
                .eq_ignore_ascii_case("active");
            let not_promoted = val
                .get("promoted_to")
                .map(Value::is_null)
                .unwrap_or(true);
            let rec = val
                .get("recurrence_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let has_proposal = val
                .get("graduation_proposal")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            enabled && active && not_promoted && (rec >= 3 || has_proposal)
        })
        .map(|val| {
            json!({
                "id": val.get("id").cloned().unwrap_or(Value::Null),
                "name": val.get("name").or_else(|| val.get("id")).cloned().unwrap_or(Value::Null),
                "recurrence_count": val.get("recurrence_count").and_then(Value::as_u64).unwrap_or(3),
            })
        })
        .collect();

    let fleet_snapshot =
        crate::routes::channels::owner_progress::collect_owner_fleet_snapshot(routes, user_id)
            .await;
    let date = now_iso.split('T').next().unwrap_or(now_iso);
    let digest_input = json!({
        "language": fleet_snapshot.lang,
        "now_ms": now_unix_ms,
        "stamp": now_iso,
        "date": date,
        "questions": questions,
        "overdue": [],
        "faults": faults,
        "deliveries": fleet_snapshot.deliveries,
        "silent": fleet_snapshot.silent_projects,
        "memory_graduations": memory_graduations,
        "error_titles": {},
    });
    let rendered = tofu_channels_router::router::digest::render_digest(&digest_input);
    let empty = rendered.get("empty").and_then(Value::as_bool).unwrap_or(
        questions.is_empty()
            && faults.is_empty()
            && fleet_snapshot.deliveries.is_empty()
            && fleet_snapshot.silent_projects.is_empty()
            && memory_graduations.is_empty(),
    );
    let body = rendered
        .get("body")
        .or_else(|| rendered.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String("router.proactive.digest.v1".to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(format!("{user_id}:{date}")));
    put_payload.insert("user_id".to_owned(), Value::from(user_id));
    put_payload.insert(
        "value".to_owned(),
        json!({
            "date": date,
            "generatedAt": now_iso,
            "generatedAtMs": now_unix_ms,
            "empty": empty,
            "questionCount": questions.len(),
            "faultCount": faults.len(),
            "deliveryCount": fleet_snapshot.deliveries.len(),
            "opportunityCount": active_opps,
            "memoryGraduationCount": memory_graduations.len(),
            "language": fleet_snapshot.lang,
            "body": body,
        }),
    );
    let user_scope = user_id.to_string();
    let (put_payload, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "proactive.digest",
        &user_scope,
        now_iso,
        put_payload,
    );
    if let Err(err) = routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        return (
            false,
            format!(
                "Proactive digest persistence failed ({date}): {}",
                err.message
            ),
        );
    }
    let delivered_channels = if empty {
        0
    } else {
        let blocking_only: Vec<Value> = questions
            .iter()
            .filter(|q| q.get("blocking").and_then(Value::as_bool).unwrap_or(false))
            .cloned()
            .collect();
        crate::routes::channels::owner_progress::deliver_proactive_digest_to_command_chats(
            routes,
            user_id,
            date,
            now_unix_ms,
            &fleet_snapshot.lang,
            &blocking_only,
            &fleet_snapshot.owner_actionable_faults,
            &fleet_snapshot.deliveries,
            &fleet_snapshot.silent_projects,
            &memory_graduations,
        )
        .await
    };
    let summary = if empty {
        format!(
            "Proactive digest checked ({date}): 0 open questions, 0 open faults, {active_opps} opportunities, 0 memory graduations"
        )
    } else {
        format!(
            "Proactive digest assembled ({date}): {} question(s), {} fault(s), {} delivery(ies), {active_opps} opportunity(s), {} memory graduation(s), delivered_channels={delivered_channels}",
            questions.len(),
            faults.len(),
            fleet_snapshot.deliveries.len(),
            memory_graduations.len()
        )
    };
    (true, summary)
}

async fn run_proactive_quiet_release_task(
    routes: &NativeRoutes,
    user_id: i64,
    now_iso: &str,
    now_unix_ms: i64,
) -> (bool, String) {
    let held_prefix = format!("{user_id}:");
    let raw_held = record_list_all(routes, user_id, "router.proactive.held.v1", &held_prefix).await;
    let mut unreleased_entries: Vec<(String, i64, Value)> = Vec::new();
    let mut render_rows: Vec<Value> = Vec::new();
    for row in raw_held {
        let Some(key) = row.get("key").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let version = row.get("version").and_then(Value::as_i64).unwrap_or(0);
        let Some(val) = row.get("value").cloned() else {
            continue;
        };
        if val.get("released").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        render_rows.push(val.clone());
        unreleased_entries.push((key, version, val));
    }

    let released =
        tofu_channels_router::router::owner_ops::render_held_release(user_id, &render_rows);
    let count = released.get("count").and_then(Value::as_u64).unwrap_or(0);
    let summary = released
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("Nothing held.")
        .to_owned();
    if count > 0 {
        for (key, version, mut val) in unreleased_entries {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("released".to_owned(), Value::Bool(true));
                obj.insert("releasedAt".to_owned(), Value::String(now_iso.to_owned()));
                obj.insert("releasedAtMs".to_owned(), Value::from(now_unix_ms));
            }
            let mut put = Map::new();
            put.insert(
                "namespace".to_owned(),
                Value::String("router.proactive.held.v1".to_owned()),
            );
            put.insert("key".to_owned(), Value::String(key.clone()));
            put.insert("user_id".to_owned(), Value::from(user_id));
            if version > 0 {
                put.insert("expected_version".to_owned(), Value::from(version));
            }
            put.insert("value".to_owned(), val);
            let (put, cmd_id) = scheduled_task_command_id(
                "record.put",
                user_id,
                "proactive.quiet-release.mark",
                &key,
                now_iso,
                put,
            );
            if let Err(err) = routes.command("record.put", put, Some(cmd_id)).await {
                return (
                    false,
                    format!(
                        "Quiet-hours release failed to mark held entry {key} released: {}",
                        err.message
                    ),
                );
            }
        }
        let mut receipt = Map::new();
        receipt.insert(
            "namespace".to_owned(),
            Value::String("router.proactive.quiet_release.v1".to_owned()),
        );
        receipt.insert(
            "key".to_owned(),
            Value::String(format!("{user_id}:{now_iso}")),
        );
        receipt.insert("user_id".to_owned(), Value::from(user_id));
        receipt.insert(
            "value".to_owned(),
            json!({
                "releasedAt": now_iso,
                "count": count,
                "summary": summary,
                "ownerMessage": released.get("owner_message").cloned().unwrap_or(Value::Null),
                "routerNotice": released.get("router_notice").cloned().unwrap_or(Value::Null),
                "outboxKey": released.get("outbox_key").cloned().unwrap_or(Value::Null),
            }),
        );
        let user_scope = user_id.to_string();
        let (receipt, cmd_id) = scheduled_task_command_id(
            "record.put",
            user_id,
            "proactive.quiet-release",
            &user_scope,
            now_iso,
            receipt,
        );
        if let Err(err) = routes.command("record.put", receipt, Some(cmd_id)).await {
            return (
                false,
                format!(
                    "Quiet-hours release failed to persist receipt: {}",
                    err.message
                ),
            );
        }
        if let Some(owner_msg) = released
            .get("owner_message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _delivered =
                crate::routes::channels::owner_progress::deliver_quiet_release_to_command_chats(
                    routes,
                    user_id,
                    now_iso,
                    now_unix_ms,
                    owner_msg,
                    released.get("outbox_key").and_then(Value::as_str),
                )
                .await;
        }
    }
    (true, format!("Quiet-hours release: {summary}"))
}

async fn run_provider_probe_daily_task(
    routes: &NativeRoutes,
    user_id: i64,
    now_iso: &str,
) -> (bool, String) {
    let boundary = crate::routes::model_routing::model_routing_boundary(user_id, "");
    let routing_val = match routes.query("model_routing.get", boundary.clone()).await {
        Ok(val) => val,
        Err(err) => {
            return (
                false,
                format!(
                    "Provider probe failed to read model routing: {}",
                    err.message
                ),
            );
        }
    };
    let secrets_count = match routes.query("model_routing.secret.list", boundary).await {
        Ok(Value::Array(arr)) => arr.len(),
        Ok(Value::Object(obj)) => obj
            .get("items")
            .or_else(|| obj.get("secrets"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        _ => 0,
    };
    let doc = routing_val
        .get("document")
        .and_then(Value::as_object)
        .or_else(|| routing_val.as_object());
    let providers = doc
        .and_then(|d| d.get("providers"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let deployments = doc
        .and_then(|d| d.get("deployments"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let enabled_providers = providers
        .iter()
        .filter(|p| p.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .count();
    let enabled_deployments = deployments
        .iter()
        .filter(|d| d.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .count();
    let probe_receipt = json!({
        "probedAt": now_iso,
        "providersTotal": providers.len(),
        "providersEnabled": enabled_providers,
        "deploymentsTotal": deployments.len(),
        "deploymentsEnabled": enabled_deployments,
        "storedSecrets": secrets_count,
        "healthScopeSample": tofu_model_routing::health::classify_failure(None, "connection_error"),
    });
    let mut put = Map::new();
    put.insert(
        "namespace".to_owned(),
        Value::String("model_routing.probe_audit.v1".to_owned()),
    );
    put.insert("key".to_owned(), Value::String(format!("{user_id}:latest")));
    put.insert("user_id".to_owned(), Value::from(user_id));
    put.insert("value".to_owned(), probe_receipt);
    let user_scope = user_id.to_string();
    let (put, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "provider.probe.daily",
        &user_scope,
        now_iso,
        put,
    );
    if let Err(err) = routes.command("record.put", put, Some(cmd_id)).await {
        return (
            false,
            format!(
                "Provider health audit failed to persist receipt: {}",
                err.message
            ),
        );
    }
    (
        true,
        format!(
            "Provider health audit completed: {enabled_providers}/{} provider(s), {enabled_deployments}/{} deployment(s), {secrets_count} stored secret(s)",
            providers.len(),
            deployments.len()
        ),
    )
}

async fn run_model_intelligence_daily_task(routes: &NativeRoutes, user_id: i64) -> (bool, String) {
    let receipt = crate::routes::model_intelligence::run_scheduled_model_intelligence_refresh(
        routes, user_id,
    )
    .await;
    let models_checked = receipt
        .get("models_checked")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let applied_count = receipt
        .get("pricing_applied")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let openrouter_status = receipt
        .get("openrouter_status")
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    let aa_status = receipt
        .get("aa_status")
        .and_then(Value::as_str)
        .unwrap_or("no_key");
    (
        true,
        format!(
            "Model intelligence refresh completed: {models_checked} model(s), {applied_count} pricing update(s) applied, openrouter={openrouter_status}, aa={aa_status}"
        ),
    )
}

async fn run_daily_optimizer_task(
    routes: &NativeRoutes,
    user_id: i64,
    now_iso: &str,
) -> (bool, String) {
    let metrics_observed = routes.query("system.metrics", Map::new()).await.is_ok();
    let bindings = record_list_all(
        routes,
        user_id,
        "project.coordination.binding.v1",
        &format!("{user_id}:"),
    )
    .await;
    let project_paths: Vec<std::path::PathBuf> = bindings
        .into_iter()
        .filter_map(|row| {
            row.get("value")
                .and_then(|v| v.get("projectPath").or_else(|| v.get("project_path")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(std::path::PathBuf::from)
        })
        .filter(|p| p.is_dir())
        .collect();
    let (projects_checked, memory_items_total, adopted_legacy) = crate::spawn_blocking(move || {
        let mut checked = 0usize;
        let mut total_items = 0usize;
        let mut adopted = 0usize;
        for dir in project_paths {
            let store = tofu_memory::project_memory::ProjectMemoryStore::new(&dir);
            if let Ok(report) = store.adopt_legacy_flat_memories() {
                adopted += report.adopted_ids.len();
            }
            if let Ok(snap) = store.snapshot(false) {
                checked += 1;
                total_items += snap.items.len();
            }
        }
        (checked, total_items, adopted)
    })
    .await
    .unwrap_or((0, 0, 0));

    let mut put = Map::new();
    put.insert(
        "namespace".to_owned(),
        Value::String("system.daily_optimizer.v1".to_owned()),
    );
    put.insert("key".to_owned(), Value::String(format!("{user_id}:latest")));
    put.insert("user_id".to_owned(), Value::from(user_id));
    put.insert(
        "value".to_owned(),
        json!({
            "ranAt": now_iso,
            "metricsObserved": metrics_observed,
            "projectsChecked": projects_checked,
            "memoryItemsTotal": memory_items_total,
            "legacyAdopted": adopted_legacy,
        }),
    );
    let user_scope = user_id.to_string();
    let (put, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "daily.optimizer",
        &user_scope,
        now_iso,
        put,
    );
    if let Err(err) = routes.command("record.put", put, Some(cmd_id)).await {
        return (
            false,
            format!("Daily optimizer failed to persist receipt: {}", err.message),
        );
    }
    (
        true,
        format!(
            "Daily optimizer hygiene completed: {projects_checked} project(s) audited, {memory_items_total} memory item(s), {adopted_legacy} legacy adopted, storage_metrics={metrics_observed}"
        ),
    )
}

fn task_creator_grant_project_path(task: &Value) -> Option<String> {
    let raw = task.get("tools_config")?;
    let parsed_owned;
    let obj = match raw {
        Value::Object(map) => map,
        Value::String(text) => {
            parsed_owned = serde_json::from_str::<Value>(text).ok()?;
            parsed_owned.as_object()?
        }
        _ => return None,
    };
    obj.get(tofu_scheduler::contract::CREATOR_GRANT_KEY)
        .and_then(|grant| {
            grant
                .get("projectPath")
                .or_else(|| grant.get("project_path"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn has_pending_queued_source_prefix(
    routes: &NativeRoutes,
    user_id: i64,
    conv_id: &str,
    prefix: &str,
) -> bool {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));
    payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let Ok(Value::Array(rows)) = routes.query("queue.list", payload).await else {
        return false;
    };
    rows.iter().any(|row| {
        row.get("sourceMessageId")
            .and_then(Value::as_str)
            .is_some_and(|src| src.starts_with(prefix))
    })
}

async fn record_list_all(
    routes: &NativeRoutes,
    user_id: i64,
    namespace: &str,
    prefix: &str,
) -> Vec<Value> {
    const PROTOCOL_MAX_PAGE: usize = 1000;
    let mut out = Vec::new();
    let mut after_key: Option<String> = None;
    loop {
        let mut q = Map::new();
        q.insert("namespace".to_owned(), json!(namespace));
        q.insert("user_id".to_owned(), json!(user_id));
        if !prefix.is_empty() {
            q.insert("prefix".to_owned(), json!(prefix));
        }
        if let Some(cursor) = after_key.as_deref() {
            q.insert("after_key".to_owned(), json!(cursor));
        }
        q.insert("limit".to_owned(), json!(PROTOCOL_MAX_PAGE));
        let Ok(raw) = routes.query("record.list", q).await else {
            break;
        };
        let rows = match raw {
            Value::Array(items) => items,
            Value::Object(obj) => obj
                .get("records")
                .or_else(|| obj.get("items"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let count = rows.len();
        let last_key = rows
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.extend(rows);
        if count < PROTOCOL_MAX_PAGE {
            break;
        }
        match last_key {
            Some(next) if after_key.as_deref() != Some(next.as_str()) => after_key = Some(next),
            _ => break,
        }
    }
    out
}

async fn list_active_conversation_ids(routes: &NativeRoutes, user_id: i64) -> HashSet<String> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(user_id));
    payload.insert(
        "task_kinds".to_owned(),
        json!(["conversation-attempt", "conversation-plan"]),
    );
    let Ok(raw) = routes.query("worker_job.active.list", payload).await else {
        return HashSet::new();
    };
    let rows = match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("jobs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut active = HashSet::new();
    for row in rows {
        if let Some(uid) = row.get("user_id").and_then(Value::as_i64) {
            if uid != user_id {
                continue;
            }
        }
        if let Some(cid) = row
            .get("conversation_id")
            .or_else(|| row.get("conversationId"))
            .or_else(|| row.get("convId"))
            .or_else(|| row.pointer("/payload/conversationId"))
            .or_else(|| row.pointer("/payload/conversation_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            active.insert(cid.to_owned());
        }
    }
    active
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaperGoalGap {
    verdict: String,
    blocking_gaps: Vec<String>,
    next_actions: Vec<String>,
    reasons: Vec<String>,
}

impl PaperGoalGap {
    fn measured_lines(&self) -> String {
        let mut lines = Vec::new();
        if !self.blocking_gaps.is_empty() {
            lines.push(format!("blocking_gaps: {}", self.blocking_gaps.join(" | ")));
        }
        if !self.next_actions.is_empty() {
            lines.push(format!("next_actions: {}", self.next_actions.join(" | ")));
        }
        if lines.is_empty() && !self.reasons.is_empty() {
            lines.push(format!("reasons: {}", self.reasons.join(" | ")));
        }
        lines.join("; ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodeRepoGoalGap {
    unreviewed_completed_workers: Vec<String>,
    unlanded_integration_refs: Vec<String>,
}

impl CodeRepoGoalGap {
    fn measured_lines(&self) -> String {
        let mut lines = Vec::new();
        if !self.unreviewed_completed_workers.is_empty() {
            lines.push(format!(
                "unreviewed_completed_workers: {}",
                self.unreviewed_completed_workers.join(", ")
            ));
        }
        if !self.unlanded_integration_refs.is_empty() {
            lines.push(format!(
                "unlanded_integration_refs: {}",
                self.unlanded_integration_refs.join(" | ")
            ));
        }
        lines.join("; ")
    }
}

struct ScheduledGoalGapWake {
    project_path: String,
    conversation_id: String,
    wake_key: String,
    brief: String,
}

fn goal_gap_wake_brief(project: &ProjectBoardAttentionItem) -> String {
    if let Some(goal) = &project.goal_gap {
        let measured = goal.measured_lines();
        return format!(
            "[Paper goal gap] Project '{}' (Coordinator {}): the owner's objective is a submittable manuscript. The task board is empty or completed and no live Conversation/Worker exists, but the paper submission readiness verdict is {}.\nMeasured readiness state: {}\nAn empty or completed task board does not mean the goal is achieved. Derive and dispatch the next concrete gap task(s) with delegate_project_work and keep the task board current with update_task_progress. Treat only real technical gaps as actionable; skip work only the owner can perform.",
            project.project_path,
            project.conversation_id,
            goal.verdict,
            if measured.is_empty() {
                "no additional detail".to_owned()
            } else {
                measured
            }
        );
    }
    if let Some(code_gap) = &project.code_goal_gap {
        let measured = code_gap.measured_lines();
        return format!(
            "[Code repo goal gap] Project '{}' (Coordinator {}): the task board has no open items and no live Worker is running, yet finished work remains unreviewed or unlanded.\nMeasured repo state: {}\nInspect and review completed Workers with review_project_work(action=\"accept\", land=true) and sync or report any ahead integration refs (refs/heads/tofu/integration/*) so verified work reaches the project branch.",
            project.project_path,
            project.conversation_id,
            if measured.is_empty() {
                "pending review or integration sync".to_owned()
            } else {
                measured
            }
        );
    }
    String::new()
}

#[derive(Debug, Default, Clone)]
struct ProjectBoardAttentionItem {
    project_path: String,
    conversation_id: String,
    dangling_decision: usize,
    orphaned_dispatch: usize,
    ready_to_dispatch: usize,
    unverified_in_progress: usize,
    recheckable_external_wait: usize,
    task_count: usize,
    task_key_count: usize,
    board_revision: u64,
    goal_gap: Option<PaperGoalGap>,
    code_goal_gap: Option<CodeRepoGoalGap>,
}

impl ProjectBoardAttentionItem {
    fn board_actionable_count(&self) -> usize {
        self.dangling_decision
            + self.orphaned_dispatch
            + self.ready_to_dispatch
            + self.unverified_in_progress
    }

    fn actionable_count(&self) -> usize {
        self.board_actionable_count() + usize::from(self.has_goal_gap())
    }

    fn has_board_attention(&self) -> bool {
        self.board_actionable_count() > 0 || self.recheckable_external_wait > 0
    }

    fn has_goal_gap(&self) -> bool {
        self.goal_gap.is_some() || self.code_goal_gap.is_some()
    }
}

#[derive(Debug, Default, Clone)]
struct BoardRevivalAttention {
    projects: Vec<ProjectBoardAttentionItem>,
}

impl BoardRevivalAttention {
    fn has_attention(&self) -> bool {
        !self.projects.is_empty()
    }

    fn actionable_count(&self) -> usize {
        self.projects
            .iter()
            .map(ProjectBoardAttentionItem::actionable_count)
            .sum()
    }

    fn recheckable_count(&self) -> usize {
        self.projects
            .iter()
            .map(|project| project.recheckable_external_wait)
            .sum()
    }

    fn summary_lines(&self) -> String {
        self.projects
            .iter()
            .map(|p| {
                let mut parts = Vec::new();
                if p.dangling_decision > 0 {
                    parts.push(format!("{} dangling_decision", p.dangling_decision));
                }
                if p.orphaned_dispatch > 0 {
                    parts.push(format!("{} orphaned_dispatch", p.orphaned_dispatch));
                }
                if p.ready_to_dispatch > 0 {
                    parts.push(format!("{} ready_to_dispatch", p.ready_to_dispatch));
                }
                if p.unverified_in_progress > 0 {
                    parts.push(format!(
                        "{} unverified_in_progress",
                        p.unverified_in_progress
                    ));
                }
                if p.recheckable_external_wait > 0 {
                    parts.push(format!(
                        "{} recheckable_external_wait",
                        p.recheckable_external_wait
                    ));
                }
                let mut line = format!(
                    "- {} ({}): {}",
                    p.project_path,
                    p.conversation_id,
                    parts.join(", ")
                );
                if let Some(goal) = &p.goal_gap {
                    let measured = goal.measured_lines();
                    line.push_str(&format!(
                        "\n  goal_gap verdict={} (task board empty/completed, no live work){}",
                        goal.verdict,
                        if measured.is_empty() {
                            String::new()
                        } else {
                            format!("; {measured}")
                        }
                    ));
                }
                if let Some(code_gap) = &p.code_goal_gap {
                    let measured = code_gap.measured_lines();
                    line.push_str(&format!(
                        "\n  code_goal_gap (task board empty/completed, no live work){}",
                        if measured.is_empty() {
                            String::new()
                        } else {
                            format!("; {measured}")
                        }
                    ));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Deterministic paper-goal gap from the existing tofu-paper submission
/// readiness projection. `None` means the paper objective is met (`green` with
/// no blocking gaps) or the project is not a paper project.
fn paper_goal_gap_from_overview(
    overview: &tofu_paper::project_overview::PaperProjectOverview,
) -> Option<PaperGoalGap> {
    if !overview.is_paper_project {
        return None;
    }
    let primary = overview.manuscripts.first()?;
    let readiness = &primary.submission_readiness;
    let verdict = readiness.verdict.trim().to_ascii_lowercase();
    let verdict = if verdict.is_empty() {
        "unknown".to_owned()
    } else {
        verdict
    };
    if verdict == "green" && readiness.blocking_gaps.is_empty() {
        return None;
    }
    Some(PaperGoalGap {
        verdict,
        blocking_gaps: readiness.blocking_gaps.clone(),
        next_actions: readiness.next_actions.clone(),
        reasons: readiness.reasons.clone(),
    })
}

/// Evaluate the owner's submittable-manuscript goal from the existing
/// deterministic tofu-paper project overview/readiness analysis (no LLM, no
/// paid API, no timeout or backoff constant).
async fn evaluate_paper_goal_gap(project_path: &str) -> Option<PaperGoalGap> {
    let project_path = project_path.to_owned();
    let input = tofu_paper::project_overview::PaperOverviewInput {
        project_id: tofu_paper::project_overview::stable_project_id(&project_path),
        project_path: std::path::PathBuf::from(&project_path),
        project_name: std::path::Path::new(&project_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned(),
        asset_url_prefix: String::new(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 0,
    };
    let overview =
        crate::spawn_blocking(move || tofu_paper::project_overview::analyze_paper_project(&input))
            .await
            .ok()?;
    paper_goal_gap_from_overview(&overview)
}

/// Evaluate code-repo goal gaps for non-paper bound projects with an empty or
/// all-terminal board and zero live workers: detects completed unreviewed
/// worker assignments OR unlanded Layer 1 integration refs
/// (`refs/heads/tofu/integration/*` ahead of `HEAD`) so code Leads never sit
/// silently idle with finished unreviewed/unlanded work.
async fn evaluate_code_repo_goal_gap(
    project_path: &str,
    project_assignments: &[&Value],
) -> Option<CodeRepoGoalGap> {
    let mut unreviewed: Vec<String> = project_assignments
        .iter()
        .filter(|doc| {
            doc.get("status").and_then(Value::as_str) == Some("completed")
                && doc
                    .get("review_status")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
        })
        .filter_map(|doc| {
            doc.get("assignment_id")
                .or_else(|| doc.get("assignmentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect();
    unreviewed.sort();
    unreviewed.dedup();

    let proj_dir = std::path::PathBuf::from(project_path);
    let unlanded_refs = if proj_dir.join(".git").exists() {
        let dir = proj_dir.clone();
        crate::spawn_blocking(move || {
            tofu_project::git_landing_engine::list_ahead_integration_refs(&dir)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|entry| {
                    let ref_name = entry.get("integrationRef").and_then(Value::as_str)?;
                    let ahead = entry.get("aheadCount").and_then(Value::as_u64).unwrap_or(0);
                    (ahead > 0).then(|| format!("{ref_name} (+{ahead} commit(s))"))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    if unreviewed.is_empty() && unlanded_refs.is_empty() {
        None
    } else {
        Some(CodeRepoGoalGap {
            unreviewed_completed_workers: unreviewed,
            unlanded_integration_refs: unlanded_refs,
        })
    }
}

/// Inspect all owned, active (non-paused/archived), idle project task boards
/// for actionable stalled waits (`dangling_decision`, `orphaned_dispatch`,
/// `ready_to_dispatch`, `unverified_in_progress`) and unverified actionable
/// external-resource waits (`recheckable_external_wait`). For an idle bound
/// project whose board is empty or all-terminal and has no live Worker, also
/// evaluate paper submission goal gaps OR code-repo unreviewed/unlanded work.
/// Pure structural state check — zero magic timeout or polling constants
/// (Principle 5).
async fn inspect_board_revival_attention(
    routes: &NativeRoutes,
    user_id: i64,
    router_home: &str,
    watchdog_home: &str,
    active_convs: &HashSet<String>,
) -> BoardRevivalAttention {
    let Ok(owner_u64) = u64::try_from(user_id) else {
        return BoardRevivalAttention::default();
    };
    let prefix = format!("{user_id}:");
    let (binding_rows, question_rows, assignment_rows) = tokio::join!(
        record_list_all(routes, user_id, "project.coordination.binding.v1", &prefix),
        record_list_all(
            routes,
            user_id,
            crate::routes::router::QUESTIONS_NAMESPACE,
            &prefix
        ),
        record_list_all(
            routes,
            user_id,
            tofu_contracts::worker_assignment::NAMESPACE,
            &prefix
        ),
    );
    if binding_rows.is_empty() {
        return BoardRevivalAttention::default();
    }

    let norm_router = crate::routes::normalize_project_path(router_home);
    let norm_watchdog = crate::routes::normalize_project_path(watchdog_home);

    let mut open_questions_by_conv: HashMap<String, HashSet<String>> = HashMap::new();
    for row in question_rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if let Some(owner) = val.get("owner").and_then(Value::as_i64) {
            if owner != user_id {
                continue;
            }
        }
        if val.get("status").and_then(Value::as_str) != Some("open") {
            continue;
        }
        let Some(cid) = val
            .get("coordinatorId")
            .or_else(|| val.get("coordinator_id"))
            .or_else(|| val.get("conversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let entry = open_questions_by_conv.entry(cid.to_owned()).or_default();
        for field in ["guidanceId", "guidance_id", "questionId", "question_id"] {
            if let Some(id) = val
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.insert(id.to_owned());
            }
        }
    }

    let mut items = Vec::new();
    for row in binding_rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if let Some(owner) = val
            .get("user_id")
            .or_else(|| val.get("owner"))
            .and_then(Value::as_i64)
        {
            if owner != user_id {
                continue;
            }
        }
        if val.get("availability").and_then(Value::as_str) == Some("unavailable") {
            continue;
        }
        let Some(raw_project) = val
            .get("projectPath")
            .or_else(|| val.get("project_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let project = crate::routes::normalize_project_path(raw_project);
        if project.is_empty() || project == norm_router || project == norm_watchdog {
            continue;
        }
        let Some(conv_id) = val
            .get("conversationId")
            .or_else(|| val.get("conversation_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if active_convs.contains(conv_id) {
            continue;
        }
        if matches!(
            admits_new_project_work(routes, user_id, &project).await,
            Ok(false)
        ) {
            continue;
        }

        let project_assignments: Vec<&Value> = assignment_rows
            .iter()
            .filter_map(|r| r.get("value").filter(|v| v.is_object()))
            .filter(|doc| {
                let doc_proj = doc
                    .get("project_path")
                    .or_else(|| doc.get("projectPath"))
                    .and_then(Value::as_str)
                    .map(crate::routes::normalize_project_path)
                    .unwrap_or_default();
                let parent = doc
                    .get("parent_conversation_id")
                    .or_else(|| doc.get("parentConversationId"))
                    .and_then(Value::as_str);
                doc_proj == project || parent == Some(conv_id)
            })
            .collect();

        let head_key = tofu_turn_lifecycle::task_history::progress_head_key(owner_u64, &project);
        let mut q = Map::new();
        q.insert(
            "namespace".to_owned(),
            Value::String("project.coordinator.progress.v1".to_owned()),
        );
        q.insert("user_id".to_owned(), Value::from(user_id));
        q.insert("key".to_owned(), Value::String(head_key));
        let Ok(head_rec) = routes.query("record.get", q).await else {
            continue;
        };
        let empty_tasks: Vec<Value> = Vec::new();
        let board_val = head_rec
            .pointer("/value/board")
            .filter(|v| v.is_object())
            .unwrap_or(&Value::Null);
        let tasks = board_val
            .get("tasks")
            .and_then(Value::as_array)
            .unwrap_or(&empty_tasks);
        let task_keys: Vec<String> = head_rec
            .pointer("/value/taskKeys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let task_key_count = task_keys.len();
        let board_revision = board_val
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let has_open_tasks = tasks.iter().any(|t| {
            matches!(
                t.get("status").and_then(Value::as_str),
                Some("pending" | "in_progress")
            )
        });
        if !has_open_tasks {
            // Clearing or completing the task board never proves the owner's
            // objective is met. For an idle bound project with no live Worker
            // and no open board row (including owner-only waits, which stay
            // pending), evaluate paper submission readiness OR code-repo
            // unreviewed/unlanded work so Leads never sit silently idle.
            match crate::routes::projects::load_live_assignment_ids_for_project(
                routes, user_id, &project, conv_id,
            )
            .await
            {
                Ok(ids) if ids.is_empty() => {}
                // Live Worker or transient storage failure: never wake.
                _ => continue,
            }
            if let Some(goal_gap) = evaluate_paper_goal_gap(&project).await {
                items.push(ProjectBoardAttentionItem {
                    project_path: project,
                    conversation_id: conv_id.to_owned(),
                    dangling_decision: 0,
                    orphaned_dispatch: 0,
                    ready_to_dispatch: 0,
                    unverified_in_progress: 0,
                    recheckable_external_wait: 0,
                    task_count: tasks.len(),
                    task_key_count,
                    board_revision,
                    goal_gap: Some(goal_gap),
                    code_goal_gap: None,
                });
            } else if let Some(code_goal_gap) =
                evaluate_code_repo_goal_gap(&project, &project_assignments).await
            {
                items.push(ProjectBoardAttentionItem {
                    project_path: project,
                    conversation_id: conv_id.to_owned(),
                    dangling_decision: 0,
                    orphaned_dispatch: 0,
                    ready_to_dispatch: 0,
                    unverified_in_progress: 0,
                    recheckable_external_wait: 0,
                    task_count: tasks.len(),
                    task_key_count,
                    board_revision,
                    goal_gap: None,
                    code_goal_gap: Some(code_goal_gap),
                });
            }
            continue;
        }

        let needs_live_probe = tasks.iter().any(|t| {
            let st = t.get("status").and_then(Value::as_str);
            st == Some("in_progress")
                || (st == Some("pending")
                    && matches!(
                        t.pointer("/blocker/kind").and_then(Value::as_str),
                        Some("active_dispatch" | "blocked_by_dependency")
                    ))
        });
        let live_assignments = if needs_live_probe {
            match crate::routes::projects::load_live_assignment_ids_for_project(
                routes, user_id, &project, conv_id,
            )
            .await
            {
                Ok(ids) => ids,
                // Fail closed on transient storage errors so we never misclassify live workers.
                Err(_) => continue,
            }
        } else {
            HashSet::new()
        };

        let mut dependency_phases: HashMap<String, String> = HashMap::new();
        for doc in &project_assignments {
            let Some(aid) = doc
                .get("assignment_id")
                .or_else(|| doc.get("assignmentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let phase = if live_assignments.contains(aid) {
                "active"
            } else {
                match doc.get("status").and_then(Value::as_str).unwrap_or("") {
                    "completed" => {
                        if doc.get("landed").and_then(Value::as_bool) == Some(true)
                            || doc.get("review_status").and_then(Value::as_str) == Some("accepted")
                        {
                            "delivered"
                        } else {
                            "awaiting_review"
                        }
                    }
                    "running" | "pending" => "orphaned",
                    _ => "ended",
                }
            };
            dependency_phases.insert(aid.to_owned(), phase.to_owned());
        }

        let empty_q = HashSet::new();
        let active_q = open_questions_by_conv.get(conv_id).unwrap_or(&empty_q);
        let padded_keys: Vec<String> = if task_keys.len() == tasks.len() {
            task_keys
        } else {
            (0..tasks.len()).map(|i| format!("row-{i}")).collect()
        };
        let evidence_rows =
            tofu_turn_lifecycle::progress::build_board_evidence_rows_with_dependencies(
                board_val,
                &padded_keys,
                &live_assignments,
                active_q,
                Some(&dependency_phases),
            );
        let diag = tofu_turn_lifecycle::progress::summarize_wait_diagnostics(
            tasks,
            Some(&evidence_rows),
            Some(active_q),
            Some(&live_assignments),
            Some(&dependency_phases),
        );
        // Only treat unverified_in_progress as actionable when zero live workers exist.
        let actionable_unverified = if live_assignments.is_empty() {
            diag.unverified_in_progress
        } else {
            0
        };
        if diag.dangling_decision > 0
            || diag.orphaned_dispatch > 0
            || diag.ready_to_dispatch > 0
            || actionable_unverified > 0
            || diag.external_resource > 0
        {
            items.push(ProjectBoardAttentionItem {
                project_path: project,
                conversation_id: conv_id.to_owned(),
                dangling_decision: diag.dangling_decision,
                orphaned_dispatch: diag.orphaned_dispatch,
                ready_to_dispatch: diag.ready_to_dispatch,
                unverified_in_progress: actionable_unverified,
                recheckable_external_wait: diag.external_resource,
                task_count: tasks.len(),
                task_key_count,
                board_revision,
                goal_gap: None,
                code_goal_gap: None,
            });
        }
    }

    items.sort_by(|a, b| a.project_path.cmp(&b.project_path));
    BoardRevivalAttention { projects: items }
}

struct OpenWatchdogSignals {
    total: usize,
    newest_seen_ms: u64,
    entries: Vec<(String, u64)>,
}

fn parse_signal_timestamp_ms(value: Option<&Value>) -> Option<u64> {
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
    val.as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
        .and_then(|dt| u64::try_from(dt.timestamp_millis()).ok())
}

fn watchdog_signal_seen_ms(val: &Map<String, Value>) -> u64 {
    parse_signal_timestamp_ms(val.get("last_seen_ms"))
        .or_else(|| parse_signal_timestamp_ms(val.get("updatedAtMs")))
        .or_else(|| parse_signal_timestamp_ms(val.get("createdAtMs")))
        .or_else(|| parse_signal_timestamp_ms(val.get("last_seen_at")))
        .or_else(|| parse_signal_timestamp_ms(val.get("updated_at")))
        .or_else(|| parse_signal_timestamp_ms(val.get("created_at")))
        .unwrap_or(0)
}

async fn inspect_open_watchdog_signals(routes: &NativeRoutes, user_id: i64) -> OpenWatchdogSignals {
    let open_prefix = format!("{user_id}:");
    let (live_rows, open_rows) = tokio::join!(
        record_list_all(routes, user_id, "watchdog.signals.v1", "sig:"),
        record_list_all(routes, user_id, "router.watchdog.open.v1", &open_prefix),
    );
    let mut seen = std::collections::HashSet::new();
    let mut newest_seen_ms = 0u64;
    let mut entries: Vec<(String, u64)> = Vec::new();
    for row in live_rows {
        if let Some(val) = row.get("value").and_then(Value::as_object) {
            if val.get("status").and_then(Value::as_str) == Some("open") {
                let sig_conv = val
                    .get("conversation_id")
                    .or_else(|| val.get("conversationId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if crate::routes::router::is_ephemeral_probe_conv_id(sig_conv) {
                    continue;
                }
                if let Some(id) = val
                    .get("id")
                    .or_else(|| val.get("signalId"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("key").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                {
                    if seen.insert(id.to_owned()) {
                        let seen_ms = watchdog_signal_seen_ms(val);
                        newest_seen_ms = newest_seen_ms.max(seen_ms);
                        entries.push((id.to_owned(), seen_ms));
                    }
                }
            }
        }
    }
    for row in open_rows {
        if let Some(val) = row.get("value").and_then(Value::as_object) {
            let owner_ok = val
                .get("owner")
                .and_then(Value::as_i64)
                .is_none_or(|o| o == user_id);
            if owner_ok && val.get("status").and_then(Value::as_str) != Some("resolved") {
                let sig_conv = val
                    .get("conversationId")
                    .or_else(|| val.get("conversation_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if crate::routes::router::is_ephemeral_probe_conv_id(sig_conv) {
                    continue;
                }
                if let Some(id) = val
                    .get("signalId")
                    .or_else(|| val.get("id"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("key").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                {
                    if seen.insert(id.to_owned()) {
                        let seen_ms = watchdog_signal_seen_ms(val);
                        newest_seen_ms = newest_seen_ms.max(seen_ms);
                        entries.push((id.to_owned(), seen_ms));
                    }
                }
            }
        }
    }
    entries.sort();
    OpenWatchdogSignals {
        total: entries.len(),
        newest_seen_ms,
        entries,
    }
}

async fn read_watchdog_last_review_ms(routes: &NativeRoutes, user_id: i64) -> u64 {
    let mut q = Map::new();
    q.insert(
        "namespace".to_owned(),
        Value::String("watchdog.meta.v1".to_owned()),
    );
    q.insert("user_id".to_owned(), Value::from(user_id));
    q.insert(
        "key".to_owned(),
        Value::String(format!("{user_id}:last_review")),
    );
    routes
        .query("record.get", q)
        .await
        .ok()
        .and_then(|rec| {
            let val = rec.get("value")?;
            parse_signal_timestamp_ms(val.get("reviewed_at_ms"))
                .or_else(|| parse_signal_timestamp_ms(val.get("reviewed_at")))
        })
        .unwrap_or(0)
}

/// Deterministic fingerprint of the periodic Watchdog review input state:
/// board attention counts + board revision per idle project, plus the open
/// fault signal set and its seen timestamps. No wall-clock or watermark inputs:
/// unchanged state hashes identically until a real board/signal change lands.
fn watchdog_review_state_digest(
    attention: &BoardRevivalAttention,
    signals: &OpenWatchdogSignals,
) -> String {
    let mut projects: Vec<&ProjectBoardAttentionItem> = attention.projects.iter().collect();
    projects.sort_by(|a, b| {
        a.project_path
            .cmp(&b.project_path)
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    let project_state: Vec<Value> = projects
        .into_iter()
        .map(|p| {
            let (task_count, task_key_count, board_revision) = if p.has_goal_gap() {
                // Goal-gap dedupe keys only the measured objective state,
                // never completed-board prose/revision churn: the Coordinator
                // may tidy a completed board after a wake without that alone
                // re-waking it.
                (0, 0, 0)
            } else {
                (p.task_count, p.task_key_count, p.board_revision)
            };
            let mut entry = json!({
                "projectPath": p.project_path,
                "conversationId": p.conversation_id,
                "actionable": p.actionable_count(),
                "recheckable": p.recheckable_external_wait,
                "danglingDecision": p.dangling_decision,
                "orphanedDispatch": p.orphaned_dispatch,
                "readyToDispatch": p.ready_to_dispatch,
                "recheckableExternalWait": p.recheckable_external_wait,
                "taskCount": task_count,
                "taskKeyCount": task_key_count,
                "boardRevision": board_revision,
            });
            if p.unverified_in_progress > 0 {
                entry["unverifiedInProgress"] = json!(p.unverified_in_progress);
            }
            if let Some(goal) = &p.goal_gap {
                entry["goalGap"] = json!({
                    "verdict": goal.verdict,
                    "blockingGaps": goal.blocking_gaps,
                    "nextActions": goal.next_actions,
                    "reasons": goal.reasons,
                });
            }
            if let Some(code_gap) = &p.code_goal_gap {
                entry["codeGoalGap"] = json!({
                    "unreviewedCompletedWorkers": code_gap.unreviewed_completed_workers,
                    "unlandedIntegrationRefs": code_gap.unlanded_integration_refs,
                });
            }
            entry
        })
        .collect();
    let mut signal_entries = signals.entries.clone();
    signal_entries.sort();
    let signal_state: Vec<Value> = signal_entries
        .iter()
        .map(|(id, seen_ms)| json!([id, seen_ms]))
        .collect();
    sorted_json_sha256_hex(&json!({
        "projects": project_state,
        "signalCount": signals.total,
        "signalNewestSeenMs": signals.newest_seen_ms,
        "signals": signal_state,
    }))
}

async fn read_watchdog_review_state_digest(routes: &NativeRoutes, user_id: i64) -> Option<String> {
    let mut q = Map::new();
    q.insert(
        "namespace".to_owned(),
        Value::String("watchdog.meta.v1".to_owned()),
    );
    q.insert("user_id".to_owned(), Value::from(user_id));
    q.insert(
        "key".to_owned(),
        Value::String(format!("{user_id}:review_state")),
    );
    routes.query("record.get", q).await.ok().and_then(|rec| {
        rec.get("value")
            .and_then(|v| v.get("fingerprint"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

#[allow(clippy::too_many_arguments)]
async fn record_watchdog_review_state(
    routes: &NativeRoutes,
    user_id: i64,
    digest: &str,
    actionable: usize,
    recheckable: usize,
    now_iso: &str,
    now_unix_ms: i64,
) {
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String("watchdog.meta.v1".to_owned()),
    );
    put_payload.insert(
        "key".to_owned(),
        Value::String(format!("{user_id}:review_state")),
    );
    put_payload.insert("user_id".to_owned(), Value::from(user_id));
    put_payload.insert(
        "value".to_owned(),
        json!({
            "owner": user_id,
            "fingerprint": digest,
            "actionable": actionable,
            "recheckable": recheckable,
            "observedAt": now_iso,
            "observedAtMs": now_unix_ms,
        }),
    );
    let user_scope = user_id.to_string();
    let (put_payload, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "watchdog.review_state",
        &user_scope,
        now_iso,
        put_payload,
    );
    if let Err(err) = routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        eprintln!(
            "tofu-front-host: watchdog review state persistence failed: {}",
            err.message
        );
    }
}

/// Stable owner-scoped namespace for Watchdog owner notices, keyed by
/// `{user_id}:{dedupe_key}` so one digest notifies the owner at most once.
const WATCHDOG_NOTICE_NAMESPACE: &str = "watchdog.notices.v1";

fn watchdog_owner_dedupe_key(review_digest: &str) -> String {
    format!("watchdog-action:{review_digest}")
}

/// Per-project structured Watchdog action fields: existing board-review fields
/// plus deterministic severity/action kind/target/dedupe key (no clock input).
fn watchdog_action_fields(
    project: &ProjectBoardAttentionItem,
    review_digest: &str,
    user_id: i64,
) -> Map<String, Value> {
    let actionable = project.actionable_count();
    let recheckable = project.recheckable_external_wait;
    let (severity, action_kind) = if project.board_actionable_count() > 0 {
        ("attention", "board_revival")
    } else if project.has_goal_gap() {
        ("attention", "goal_gap")
    } else {
        ("info", "external_recheck")
    };
    let mut fields = Map::new();
    fields.insert("owner".into(), json!(user_id));
    fields.insert("projectPath".into(), json!(project.project_path));
    fields.insert("conversationId".into(), json!(project.conversation_id));
    fields.insert("actionable".into(), json!(actionable));
    fields.insert("recheckable".into(), json!(recheckable));
    fields.insert("revivable".into(), json!(actionable + recheckable));
    fields.insert("danglingDecision".into(), json!(project.dangling_decision));
    fields.insert("orphanedDispatch".into(), json!(project.orphaned_dispatch));
    fields.insert("readyToDispatch".into(), json!(project.ready_to_dispatch));
    fields.insert(
        "recheckableExternalWait".into(),
        json!(project.recheckable_external_wait),
    );
    fields.insert("taskCount".into(), json!(project.task_count));
    fields.insert("taskKeyCount".into(), json!(project.task_key_count));
    fields.insert("boardRevision".into(), json!(project.board_revision));
    fields.insert("severity".into(), json!(severity));
    fields.insert("action_kind".into(), json!(action_kind));
    fields.insert(
        "owner_action_target".into(),
        json!(format!(
            "{}#{}",
            project.project_path, project.conversation_id
        )),
    );
    fields.insert(
        "dedupe_key".into(),
        json!(watchdog_owner_dedupe_key(review_digest)),
    );
    if let Some(goal) = &project.goal_gap {
        fields.insert("goalVerdict".into(), json!(goal.verdict));
        fields.insert("goalBlockingGaps".into(), json!(goal.blocking_gaps));
        fields.insert("goalNextActions".into(), json!(goal.next_actions));
    }
    if let Some(code_gap) = &project.code_goal_gap {
        fields.insert(
            "codeUnreviewedWorkers".into(),
            json!(code_gap.unreviewed_completed_workers),
        );
        fields.insert(
            "codeUnlandedIntegrationRefs".into(),
            json!(code_gap.unlanded_integration_refs),
        );
    }
    fields
}

/// Deterministic owner notice payload derived from the first actionable board
/// (or first board for info-only notices); order-independent over projects.
fn watchdog_owner_notice_payload(
    projects: &[ProjectBoardAttentionItem],
    review_digest: &str,
    user_id: i64,
    open_signals: usize,
    now_iso: &str,
    now_unix_ms: i64,
) -> Map<String, Value> {
    let mut ordered: Vec<&ProjectBoardAttentionItem> = projects.iter().collect();
    ordered.sort_by(|a, b| {
        a.project_path
            .cmp(&b.project_path)
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    let primary = ordered
        .iter()
        .find(|p| p.actionable_count() > 0)
        .or_else(|| ordered.first())
        .copied();
    let actionable_total: usize = projects
        .iter()
        .map(ProjectBoardAttentionItem::actionable_count)
        .sum();
    let recheckable_total: usize = projects.iter().map(|p| p.recheckable_external_wait).sum();
    let notice = primary.map_or_else(
        || {
            let mut f = Map::new();
            f.insert("owner".into(), json!(user_id));
            f.insert("severity".into(), json!("info"));
            f.insert("action_kind".into(), json!("external_recheck"));
            f.insert("owner_action_target".into(), Value::Null);
            f.insert(
                "dedupe_key".into(),
                json!(watchdog_owner_dedupe_key(review_digest)),
            );
            f
        },
        |p| watchdog_action_fields(p, review_digest, user_id),
    );
    let mut payload = Map::new();
    payload.insert("owner".into(), json!(user_id));
    payload.insert("kind".into(), json!("watchdog.owner_notice"));
    payload.insert("seen".into(), Value::Bool(false));
    payload.insert("observedAt".into(), json!(now_iso));
    payload.insert("observedAtMs".into(), json!(now_unix_ms));
    payload.insert("actionable".into(), json!(actionable_total));
    payload.insert("recheckable".into(), json!(recheckable_total));
    payload.insert("openSignals".into(), json!(open_signals));
    payload.insert("stateDigest".into(), json!(review_digest));
    for (k, v) in notice {
        payload.insert(k, v);
    }
    payload
}

/// Write the owner notice once per dedupe key via the existing owner-scoped
/// `record.put` API; an existing record for the same key is a silent no-op.
#[allow(clippy::too_many_arguments)]
async fn record_watchdog_owner_notice(
    routes: &NativeRoutes,
    user_id: i64,
    review_digest: &str,
    projects: &[ProjectBoardAttentionItem],
    open_signals: usize,
    now_iso: &str,
    now_unix_ms: i64,
) {
    let dedupe_key = watchdog_owner_dedupe_key(review_digest);
    let key = format!("{user_id}:{dedupe_key}");
    let mut q = Map::new();
    q.insert(
        "namespace".to_owned(),
        Value::String(WATCHDOG_NOTICE_NAMESPACE.to_owned()),
    );
    q.insert("user_id".to_owned(), Value::from(user_id));
    q.insert("key".to_owned(), Value::String(key.clone()));
    let already_recorded = routes
        .query("record.get", q)
        .await
        .ok()
        .is_some_and(|rec| rec.get("value").is_some_and(|v| !v.is_null()));
    if already_recorded {
        return;
    }
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String(WATCHDOG_NOTICE_NAMESPACE.to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert("user_id".to_owned(), Value::from(user_id));
    put_payload.insert(
        "value".to_owned(),
        Value::Object(watchdog_owner_notice_payload(
            projects,
            review_digest,
            user_id,
            open_signals,
            now_iso,
            now_unix_ms,
        )),
    );
    let user_scope = user_id.to_string();
    let (put_payload, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "watchdog.owner_notice",
        &user_scope,
        now_iso,
        put_payload,
    );
    if let Err(err) = routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        eprintln!(
            "tofu-front-host: watchdog owner notice persistence failed: {}",
            err.message
        );
    }
}

/// Ensure a durable `router.owner.attention.v1` record exists whenever
/// `watchdog_state_unchanged` suppresses a review while an actively stuck
/// board (`actionable_count() > 0`) remains unchanged across reviews, so the
/// stall is visible in Owner Attention Center instead of being silently
/// swallowed. Idempotent per `(user_id, review_digest)` and never triggers
/// duplicate Watchdog wakes or `watchdog.notices.v1` rows.
async fn ensure_stalled_board_owner_attention(
    routes: &NativeRoutes,
    user_id: i64,
    review_digest: &str,
    projects: &[ProjectBoardAttentionItem],
    now_iso: &str,
    now_unix_ms: i64,
) {
    let stuck: Vec<&ProjectBoardAttentionItem> = projects
        .iter()
        .filter(|p| p.actionable_count() > 0)
        .collect();
    if stuck.is_empty() {
        return;
    }
    let ns = tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
    let attn_id = format!(
        "wd-stalled-{}",
        &review_digest[..review_digest.len().min(20)]
    );
    let key = format!("{user_id}:{attn_id}");
    let mut q = Map::new();
    q.insert("namespace".to_owned(), Value::String(ns.to_owned()));
    q.insert("user_id".to_owned(), Value::from(user_id));
    q.insert("key".to_owned(), Value::String(key.clone()));
    if routes
        .query("record.get", q)
        .await
        .ok()
        .is_some_and(|rec| rec.get("value").is_some_and(Value::is_object))
    {
        return;
    }
    let primary = stuck[0];
    let tasks: Vec<Value> = stuck
        .iter()
        .map(|p| {
            json!({
                "title": format!(
                    "{} (ready={}, orphaned={}, dangling={}, unverified={})",
                    p.project_path,
                    p.ready_to_dispatch,
                    p.orphaned_dispatch,
                    p.dangling_decision,
                    p.unverified_in_progress
                ),
                "projectPath": p.project_path,
                "coordinatorId": p.conversation_id,
                "boardRevision": p.board_revision,
            })
        })
        .collect();
    let total_actionable: usize = stuck.iter().map(|p| p.actionable_count()).sum();
    let mut put_payload = Map::new();
    put_payload.insert("namespace".to_owned(), Value::String(ns.to_owned()));
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert("user_id".to_owned(), Value::from(user_id));
    put_payload.insert(
        "value".to_owned(),
        json!({
            "id": attn_id,
            "owner": user_id,
            "kind": "coordinator_board_stalled",
            "namespace": ns,
            "projectPath": primary.project_path,
            "coordinatorId": primary.conversation_id,
            "boardRevision": primary.board_revision,
            "stateDigest": review_digest,
            "actionable": total_actionable,
            "terminalTaskCount": total_actionable,
            "tasks": tasks,
            "status": "open",
            "createdAt": now_iso,
            "createdAtMs": now_unix_ms,
        }),
    );
    let user_scope = user_id.to_string();
    let (put_payload, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "watchdog.stalled_owner_attention",
        &user_scope,
        now_iso,
        put_payload,
    );
    if let Err(err) = routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        eprintln!(
            "[project_dispatch] failed persisting stalled_owner_attention user={user_id}: {err}"
        );
    }
}

async fn count_active_portfolio_opportunities(routes: &NativeRoutes, user_id: i64) -> usize {
    let prefix = format!("{user_id}:");
    let rows = record_list_all(routes, user_id, "router.portfolio.opportunity.v1", &prefix).await;
    if rows.is_empty() {
        return 0;
    }
    rows.iter()
        .filter(|row| {
            row.get("value")
                .and_then(Value::as_object)
                .and_then(|val| val.get("state").and_then(Value::as_str))
                .is_some_and(|state| {
                    !matches!(
                        state,
                        "closed" | "completed" | "cancelled" | "killed" | "expired"
                    )
                })
        })
        .count()
}

/// Emit one `scheduler.task` durable lead-audit record for a due task.
#[allow(clippy::too_many_arguments)]
fn emit_scheduler_task_record(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    task_type: &str,
    occurrence: &str,
    outcome: &str,
    reason_code: &str,
    success: bool,
    reason: &str,
    target_conv: Option<&str>,
    wake_key: Option<&str>,
    record_error: Option<&str>,
    state_digest: Option<&str>,
) {
    let mut fields = Map::new();
    fields.insert("owner".into(), json!(owner));
    fields.insert("task_id".into(), json!(task_id));
    fields.insert("taskType".into(), json!(task_type));
    fields.insert("occurrence".into(), json!(occurrence));
    fields.insert("outcome".into(), json!(outcome));
    fields.insert("reasonCode".into(), json!(reason_code));
    fields.insert("success".into(), json!(success));
    fields.insert("reason".into(), json!(reason));
    fields.insert(
        "targetConv".into(),
        target_conv.map_or(Value::Null, |v| Value::String(v.to_owned())),
    );
    fields.insert(
        "wakeKey".into(),
        wake_key.map_or(Value::Null, |v| Value::String(v.to_owned())),
    );
    if let Some(error) = record_error {
        fields.insert("recordError".into(), json!(error));
    }
    if let Some(digest) = state_digest {
        fields.insert("stateDigest".into(), json!(digest));
    }
    dispatch_events::record(
        &routes.logs_dir(),
        dispatch_events::SCHEDULER_TASK_KIND,
        &fields,
    );
}

/// Sweep due `scheduler.task.*` entries (Router Watchdog, Portfolio Review,
/// built-in maintenance tasks, AND general user-scheduled
/// `command`/`shell`/`agent`/`prompt`/`project_wake` cron and `once:` jobs)
/// via the native storage scheduler (`scheduler.task.claim_due`), recording each
/// execution via `scheduler.task.record_result` and `scheduler.task.update`.
pub async fn sweep_due_router_scheduler_tasks(
    routes: &Arc<NativeRoutes>,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
) -> Result<usize, DispatchError> {
    sweep_due_router_scheduler_tasks_at(
        routes,
        user_id,
        port,
        &local_now().format_iso_no_micros(),
        now_millis(),
    )
    .await
}

pub(crate) async fn sweep_due_router_scheduler_tasks_at(
    routes: &Arc<NativeRoutes>,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
    now_iso: &str,
    now_unix_ms: i64,
) -> Result<usize, DispatchError> {
    sweep_due_router_scheduler_tasks_inner(routes, user_id, port, now_iso, now_unix_ms, None).await
}

fn cron_occurrence_already_claimed(
    task: &Value,
    task_type: &str,
    schedule: &str,
    occurrence: &str,
    now_iso: &str,
) -> bool {
    use chrono::{Datelike, Timelike};

    let schedule = schedule.trim();
    if schedule.is_empty()
        || schedule.starts_with("once:")
        || schedule.starts_with("@once:")
        || tofu_scheduler::cron::validate_cron_expression(schedule).is_err()
    {
        return false;
    }
    // Cron occurrences are canonical minute keys ("YYYY-MM-DDTHH:MM").
    if occurrence.len() != 16 {
        return false;
    }
    let Ok(occ_at) = chrono::NaiveDateTime::parse_from_str(occurrence, "%Y-%m-%dT%H:%M") else {
        return false;
    };
    // The occurrence must be the schedule's slot at that minute, not an
    // arbitrary string that merely looks like a minute key.
    if tofu_scheduler::cron::scheduled_occurrence_parts(
        schedule,
        occ_at.year(),
        occ_at.month(),
        occ_at.day(),
        occ_at.hour(),
        occ_at.minute(),
    )
    .ok()
    .as_deref()
        != Some(occurrence)
    {
        return false;
    }
    let Some(now) = tofu_scheduler::proactive::parse_naive_iso(now_iso) else {
        return false;
    };
    let last_claim_field = if task_type == "agent" {
        "last_poll_at"
    } else {
        "last_run"
    };
    let Some(last_claim) = task
        .get(last_claim_field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return false;
    };
    let Some(last_claim_at) = tofu_scheduler::proactive::parse_naive_iso(last_claim) else {
        return false;
    };
    // A manual trigger (`/trigger` on command/shell tasks) records its result
    // through `scheduler.task.record_result`, which also writes `last_run`.
    // That run is not a cron claim; it must not hide a real cron occurrence.
    let manual_run = last_claim_field == "last_run"
        && task
            .get("last_execution_task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|id| {
                id.starts_with("sched-cmd-manual:") || id.starts_with("proactive:manual:")
            })
        && task
            .get("last_execution_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(|at| at.is_empty() || at == last_claim);
    if !manual_run
        && tofu_scheduler::cron::scheduled_occurrence_parts(
            schedule,
            last_claim_at.year(),
            last_claim_at.month(),
            last_claim_at.day(),
            last_claim_at.hour(),
            last_claim_at.minute(),
        )
        .ok()
        .as_deref()
            == Some(occurrence)
    {
        // The stored claim timestamp belongs to this same cron occurrence:
        // it was already claimed/executed/attempted.
        return true;
    }
    // The claim layer refuses any claim within `DUE_CLAIM_INTERVAL_SECONDS`
    // of the stored claim timestamp, even when the minute (occurrence)
    // changed. Mirror that existing contract so a cross-minute tick does not
    // issue an RPC that is guaranteed to be refused.
    now.signed_duration_since(last_claim_at)
        < chrono::Duration::seconds(tofu_scheduler::contract::DUE_CLAIM_INTERVAL_SECONDS)
}

/// Claim due tasks synchronously in this tick, then hand each claimed
/// occurrence to its own task so one slow shell command (up to 300 s), condition
/// probe, or maintenance runner never delays the next owner's DAG sweep or
/// stall reaper. The returned count is the number of occurrences claimed and
/// dispatched in this tick.
async fn sweep_due_router_scheduler_tasks_inner(
    routes: &Arc<NativeRoutes>,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
    now_iso: &str,
    now_unix_ms: i64,
    mut spawned: Option<&mut Vec<tokio::task::JoinHandle<bool>>>,
) -> Result<usize, DispatchError> {
    let mut list_payload = Map::new();
    list_payload.insert("user_id".to_owned(), Value::from(user_id));
    let raw = routes.query("scheduler.task.list", list_payload).await?;
    let Some(tasks) = raw.as_array() else {
        return Ok(0);
    };
    let router_home_path = crate::routes::resolve_realpath_lexical(
        &routes.data_dir().join("router").join(user_id.to_string()),
    );
    let _ = std::fs::create_dir_all(&router_home_path);
    let router_home = router_home_path.to_string_lossy().into_owned();
    let watchdog_home = crate::routes::resolve_realpath_lexical(
        &routes
            .data_dir()
            .join("router")
            .join(user_id.to_string())
            .join(".tofu-watchdog"),
    )
    .to_string_lossy()
    .into_owned();

    let mut eligible: Vec<&Value> = Vec::new();
    let mut due_items: Vec<(&Value, bool, Option<String>)> = Vec::new();
    for task in tasks {
        let enabled = task.get("enabled") == Some(&Value::Bool(true))
            || task.get("enabled").and_then(Value::as_i64) == Some(1);
        if !enabled {
            continue;
        }
        if let Some(expires_at) = task
            .get("expires_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if expires_at <= now_iso {
                continue;
            }
        }
        let max_exec = task
            .get("max_executions")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let exec_count = task
            .get("execution_count")
            .or_else(|| task.get("run_count"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if max_exec > 0 && exec_count >= max_exec {
            continue;
        }
        let system_key = task.get("system_key").and_then(Value::as_str).unwrap_or("");
        let task_type = task
            .get("task_type")
            .and_then(Value::as_str)
            .unwrap_or("agent");
        // Tasks with dedicated native host schedules in `tofu-server` are skipped here
        // so they never double-execute.
        if system_key == "billing-reserve-reclaim" || task_type == "reserve_reclaim" {
            continue;
        }
        // Support `@once:<unix_ms>` used by watchdog rechecks alongside canonical
        // `once:YYYY-MM-DD HH:MM` and 5-field cron evaluated via `tofu-scheduler`.
        // Skip already-claimed or executed `@once:` rows (non-empty `last_run`,
        // `run_count > 0`, or `execution_count > 0`) so they never re-enter
        // `due_items` on subsequent 15s ticks and spam `claim_not_granted`.
        if let Some(schedule) = task.get("schedule").and_then(Value::as_str) {
            if let Some(raw_ms) = schedule.strip_prefix("@once:") {
                if let Ok(due_ms) = raw_ms.trim().parse::<i64>() {
                    let run_count = task.get("run_count").and_then(Value::as_i64).unwrap_or(0);
                    let has_last_run = task
                        .get("last_run")
                        .or_else(|| task.get("last_run_at"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    if now_unix_ms >= due_ms && run_count == 0 && exec_count == 0 && !has_last_run {
                        due_items.push((task, true, Some(schedule.to_owned())));
                    }
                    continue;
                }
            }
        }
        eligible.push(task);
    }

    let eligible_owned: Vec<Value> = eligible.iter().map(|t| (*t).clone()).collect();
    if let Ok(actions) = tofu_scheduler::manager::evaluate_due_tasks(&eligible_owned, &[], now_iso)
    {
        for action in actions {
            let Some(index) = action
                .get("index")
                .and_then(Value::as_u64)
                .map(|i| i as usize)
            else {
                continue;
            };
            let Some(&task) = eligible.get(index) else {
                continue;
            };
            let occurrence = action
                .get("occurrence")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match action.get("kind").and_then(Value::as_str) {
                Some("once_due") => due_items.push((task, true, occurrence)),
                Some("cron_due") => due_items.push((task, false, occurrence)),
                Some("once_invalid") => {
                    if let Some(task_id) = task
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let task_type = task
                            .get("task_type")
                            .and_then(Value::as_str)
                            .unwrap_or("agent");
                        let mut fields = Map::new();
                        fields.insert("owner".into(), json!(user_id));
                        fields.insert("task_id".into(), json!(task_id));
                        fields.insert("taskType".into(), json!(task_type));
                        fields.insert(
                            "occurrence".into(),
                            json!(task.get("schedule").and_then(Value::as_str).unwrap_or("")),
                        );
                        fields.insert("outcome".into(), json!("skipped"));
                        fields.insert("reasonCode".into(), json!("invalid_once_schedule"));
                        fields.insert("success".into(), json!(false));
                        fields.insert(
                            "reason".into(),
                            json!("Invalid one-time schedule; task disabled"),
                        );
                        fields.insert("targetConv".into(), Value::Null);
                        fields.insert("wakeKey".into(), Value::Null);
                        dispatch_events::record(
                            &routes.logs_dir(),
                            dispatch_events::SCHEDULER_TASK_KIND,
                            &fields,
                        );
                        let mut disable = Map::new();
                        disable.insert("task_id".into(), json!(task_id));
                        disable.insert("user_id".into(), json!(user_id));
                        disable.insert("enabled".into(), json!(false));
                        disable.insert("updated_at".into(), json!(now_iso));
                        disable.insert("last_execution_status".into(), json!("error"));
                        let (disable, disable_cmd_id) = scheduled_task_command_id(
                            "scheduler.task.update",
                            user_id,
                            "scheduler.disable-invalid-once",
                            task_id,
                            now_iso,
                            disable,
                        );
                        if let Err(err) = routes
                            .command("scheduler.task.update", disable, Some(disable_cmd_id))
                            .await
                        {
                            eprintln!(
                                "[project_dispatch] failed disabling invalid one-time task={task_id} user={user_id}: {err}"
                            );
                        }
                        let mut rec = Map::new();
                        rec.insert("task_id".into(), json!(task_id));
                        rec.insert("user_id".into(), json!(user_id));
                        rec.insert("now".into(), json!(now_iso));
                        rec.insert("success".into(), json!(false));
                        rec.insert(
                            "result".into(),
                            json!(format!(
                                "Invalid one-time schedule '{}'; task disabled",
                                action.get("schedule").and_then(Value::as_str).unwrap_or("")
                            )),
                        );
                        let (rec, rec_cmd_id) = scheduled_task_command_id(
                            "scheduler.task.record_result",
                            user_id,
                            "scheduler.result",
                            task_id,
                            now_iso,
                            rec,
                        );
                        if let Err(err) = routes
                            .command("scheduler.task.record_result", rec, Some(rec_cmd_id))
                            .await
                        {
                            eprintln!(
                                "[project_dispatch] failed recording invalid one-time schedule result task={task_id} user={user_id}: {err}"
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut executed = 0usize;
    for (task, is_once, occurrence) in due_items {
        let Some(task_id) = task
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let system_key = task.get("system_key").and_then(Value::as_str).unwrap_or("");
        let task_type = task
            .get("task_type")
            .and_then(Value::as_str)
            .unwrap_or("agent");
        let is_commitment_due = task_type == tofu_contracts::coordinator_deadline::TASK_TYPE;
        if is_commitment_due {
            // Native coordinator deadline tasks are owned by the resident
            // storage-fenced `coordinator_deadline` recovery/delivery protocol
            // whenever a project has a live coordination binding whose revision
            // disagrees (stale task) or a native `project.coordinator.progress.v1`
            // board record. Never steal or fire those from the generic sweeper.
            let raw_cmd = task
                .get("command")
                .or_else(|| task.get("prompt"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if let Ok(parsed_cmd) = serde_json::from_str::<Value>(raw_cmd) {
                let project_path = parsed_cmd
                    .get("projectPath")
                    .or_else(|| parsed_cmd.get("project_path"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(raw_project) = project_path {
                    let normalized = crate::routes::normalize_project_path(raw_project);
                    let binding_key = format!(
                        "{user_id}:{}",
                        crate::routes::sha256_hex(normalized.as_bytes())
                    );
                    let mut bp = Map::new();
                    bp.insert(
                        "namespace".to_owned(),
                        Value::String("project.coordination.binding.v1".to_owned()),
                    );
                    bp.insert("key".to_owned(), Value::String(binding_key));
                    bp.insert("user_id".to_owned(), Value::from(user_id));
                    if let Ok(binding_row) = routes.query("record.get", bp).await {
                        if !binding_row.is_null() {
                            let binding_ver = binding_row
                                .get("version")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let cmd_rev = parsed_cmd
                                .get("bindingRevision")
                                .or_else(|| parsed_cmd.get("binding_revision"))
                                .and_then(Value::as_u64);
                            if binding_ver > 0 && cmd_rev.is_some_and(|r| r != binding_ver) {
                                continue;
                            }
                            let board_scope = tofu_contracts::coordinator_report::ReportScope {
                                owner: u64::try_from(user_id).unwrap_or(0),
                                project_path: normalized,
                                coordinator_id: binding_row
                                    .pointer("/value/conversationId")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                binding_revision: binding_ver,
                            };
                            let board_key =
                                tofu_contracts::coordinator_board::head_key(&board_scope, |text| {
                                    crate::routes::sha256_hex(text.as_bytes())
                                });
                            let mut head_p = Map::new();
                            head_p.insert(
                                "namespace".to_owned(),
                                Value::String("project.coordinator.progress.v1".to_owned()),
                            );
                            head_p.insert("key".to_owned(), Value::String(board_key));
                            head_p.insert("user_id".to_owned(), Value::from(user_id));
                            if routes
                                .query("record.get", head_p)
                                .await
                                .is_ok_and(|row| !row.is_null())
                            {
                                continue;
                            }
                        }
                    }
                }
            }
        }
        let max_exec = task
            .get("max_executions")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let exec_count = task
            .get("execution_count")
            .or_else(|| task.get("run_count"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let occurrence_text = occurrence.clone().unwrap_or_else(|| {
            task.get("schedule")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        });
        // Occurrence already claimed/executed (or still inside the claim
        // interval): short-circuit before the claim RPC to avoid claim-refused
        // audit spam (P1 #6, router_watchdog_review).
        let schedule_text = task.get("schedule").and_then(Value::as_str).unwrap_or("");
        if cron_occurrence_already_claimed(
            task,
            task_type,
            schedule_text,
            &occurrence_text,
            now_iso,
        ) {
            continue;
        }
        let mut claim_task = task.clone();
        if let Some(obj) = claim_task.as_object_mut() {
            obj.entry("user_id".to_owned())
                .or_insert_with(|| Value::from(user_id));
        }
        let Ok((_claim_op, claim_val, claim_cmd)) = tofu_scheduler::manager::claim_request(
            &claim_task,
            now_iso,
            "native-front-host",
            &json!(tofu_scheduler::contract::DUE_CLAIM_INTERVAL_SECONDS),
        ) else {
            emit_scheduler_task_record(
                routes,
                user_id,
                task_id,
                task_type,
                &occurrence_text,
                "claim-refused",
                "claim_request_invalid",
                false,
                "Scheduler claim request could not be built",
                None,
                None,
                None,
                None,
            );
            continue;
        };
        let Some(claim_payload) = claim_val.as_object().cloned() else {
            emit_scheduler_task_record(
                routes,
                user_id,
                task_id,
                task_type,
                &occurrence_text,
                "claim-refused",
                "claim_payload_invalid",
                false,
                "Scheduler claim payload was not an object",
                None,
                None,
                None,
                None,
            );
            continue;
        };
        let claimed = match routes
            .command("scheduler.task.claim_due", claim_payload, Some(claim_cmd))
            .await
        {
            Ok(res) => tofu_scheduler::manager::claim_outcome(&res),
            Err(error) => {
                eprintln!(
                    "tofu-front-host: scheduler.task.claim_due failed for {task_id}: {}",
                    error.message
                );
                emit_scheduler_task_record(
                    routes,
                    user_id,
                    task_id,
                    task_type,
                    &occurrence_text,
                    "claim-refused",
                    "claim_command_failed",
                    false,
                    &error.message,
                    None,
                    None,
                    None,
                    None,
                );
                continue;
            }
        };
        if !claimed {
            emit_scheduler_task_record(
                routes,
                user_id,
                task_id,
                task_type,
                &occurrence_text,
                "claim-refused",
                "claim_not_granted",
                false,
                "",
                None,
                None,
                None,
                None,
            );
            continue;
        }

        let exec_routes = Arc::clone(routes);
        let exec_port = Arc::clone(&port);
        let exec_task = task.clone();
        let exec_task_id = task_id.to_owned();
        let exec_task_type = task_type.to_owned();
        let exec_system_key = system_key.to_owned();
        let exec_occurrence = occurrence_text.clone();
        let exec_now_iso = now_iso.to_owned();
        let exec_router_home_path = router_home_path.clone();
        let exec_router_home = router_home.clone();
        let exec_watchdog_home = watchdog_home.clone();
        let handle = crate::spawn_task(async move {
            execute_claimed_router_scheduler_task(
                &exec_routes,
                user_id,
                exec_port,
                exec_task,
                exec_task_id,
                exec_task_type,
                exec_system_key,
                exec_occurrence,
                is_once,
                exec_count,
                max_exec,
                exec_now_iso,
                now_unix_ms,
                exec_router_home_path,
                exec_router_home,
                exec_watchdog_home,
            )
            .await
        });
        executed += 1;
        if let Some(handles) = spawned.as_deref_mut() {
            handles.push(handle);
        }
    }
    Ok(executed)
}

#[allow(clippy::too_many_arguments)]
async fn execute_claimed_router_scheduler_task(
    routes: &Arc<NativeRoutes>,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
    task: Value,
    task_id: String,
    task_type: String,
    system_key: String,
    occurrence_text: String,
    is_once: bool,
    exec_count: i64,
    max_exec: i64,
    now_iso: String,
    now_unix_ms: i64,
    router_home_path: std::path::PathBuf,
    router_home: String,
    watchdog_home: String,
) -> bool {
    let task = &task;
    let task_id = task_id.as_str();
    let task_type = task_type.as_str();
    let system_key = system_key.as_str();
    let now_iso = now_iso.as_str();
    let is_watchdog = matches!(
        system_key,
        "router-watchdog-review" | "router_watchdog_review"
    ) || task_type == "router_watchdog_review";
    let is_portfolio = matches!(
        system_key,
        "router-portfolio-review" | "router_portfolio_review"
    ) || task_type == "router_portfolio_review";
    let is_storage_backup =
        task_type == "storage_backup" || matches!(system_key, "storage-backup" | "storage_backup");
    let is_storage_reclaim = task_type == "storage_reclaim"
        || matches!(system_key, "storage-reclaim" | "storage_reclaim");
    let is_daily_report_backfill = task_type == "daily_report_backfill"
        || matches!(
            system_key,
            "daily-report-backfill" | "daily_report_backfill"
        );
    let is_proactive_digest = task_type == "proactive_digest"
        || matches!(system_key, "proactive-digest" | "proactive_digest");
    let is_proactive_quiet_release = task_type == "proactive_quiet_release"
        || matches!(
            system_key,
            "proactive-quiet-release" | "proactive_quiet_release"
        );
    let is_provider_probe_daily = task_type == "provider_probe_daily"
        || matches!(system_key, "daily-provider-probe" | "provider_probe_daily");
    let is_model_intelligence_daily = task_type == "model_intelligence_daily"
        || matches!(
            system_key,
            "model-intelligence-update" | "model_intelligence_daily"
        );
    let is_daily_optimizer = task_type == "daily_optimizer"
        || matches!(system_key, "daily-optimizer" | "daily_optimizer");
    let is_commitment_due = task_type == tofu_contracts::coordinator_deadline::TASK_TYPE;
    let is_conversational = matches!(task_type, "agent" | "prompt" | "project_wake");
    let mut reason_code = "ok";
    let mut outcome = "executed";
    let mut skip_code = "skipped";
    let mut wake_reason = "scheduled_wake";
    let mut logged_target_conv: Option<String> = None;
    let mut logged_wake_key: Option<String> = None;
    let mut watchdog_state_digest: Option<String> = None;
    let mut persist_watchdog_state: Option<(String, usize, usize)> = None;
    let mut counted_executed = false;
    let max_runtime = task
        .get("max_runtime")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .clamp(5, 300);
    let command_text = task
        .get("command")
        .or_else(|| task.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let mut exec_task_id = String::new();
    let mut exec_status = "ok";
    let mut did_execute = false;
    let mut goal_gap_extra_wakes: Vec<ScheduledGoalGapWake> = Vec::new();
    let (success, result_msg) = if task_type == "python" {
        exec_status = "skipped";
        outcome = "skipped";
        skip_code = "python_retired";
        (
            false,
            "Scheduled python tasks are retired; migrate to command, prompt, or agent".to_owned(),
        )
    } else if is_storage_backup {
        // Built-in storage backup runs deterministically against storage
        // authority, never through conversation/router chat dispatch.
        // `system.backup` waits for one online-backup epoch's outcome, which
        // the native contract bounds by the recovery point
        // (`nativeOnlineBackup.scheduledWait: epoch-outcome-within-recovery-point`):
        // hours, not one sweep tick. The claimed occurrence runs on its own
        // task and records its own result, so the epoch's wait never holds
        // this sweep or the other due tasks behind it.
        let backups_dir =
            crate::routes::resolve_realpath_lexical(&routes.data_dir().join("backups"));
        let _ = std::fs::create_dir_all(&backups_dir);
        let mut rpc_payload = Map::new();
        rpc_payload.insert(
            "destination_dir".to_owned(),
            Value::String(backups_dir.to_string_lossy().into_owned()),
        );
        let backup_routes = Arc::clone(routes);
        let backup_task_id = task_id.to_owned();
        let backup_now_iso = now_iso.to_owned();
        let backup_task_type = task_type.to_owned();
        let backup_occurrence = occurrence_text.clone();
        let backup_exec_task_id = format!("sched-backup:{task_id}:{now_iso}");
        crate::spawn_task(async move {
            let (success, result, exec_status, did_execute, reason_code) = match backup_routes
                .command("system.backup", rpc_payload, None)
                .await
            {
                Ok(val) => {
                    let summary = tofu_scheduler::manager::format_storage_backup(&val)
                        .unwrap_or_else(|_| "Storage backup completed".to_owned());
                    (true, summary, "ok", true, "storage_backup_completed")
                }
                Err(error) => (
                    false,
                    format!("storage backup failed: {}", error.message),
                    "error",
                    false,
                    "storage_backup_failed",
                ),
            };
            record_scheduled_task_outcome(
                &backup_routes,
                user_id,
                &backup_task_id,
                &backup_now_iso,
                ScheduledTaskOutcome {
                    success,
                    result,
                    exec_status,
                    outcome: "executed",
                    reason_code,
                    task_type: backup_task_type,
                    occurrence: backup_occurrence,
                    target_conv: None,
                    wake_key: None,
                    exec_task_id: backup_exec_task_id,
                    did_execute,
                    exec_count,
                    max_exec,
                    is_once,
                    state_digest: None,
                },
            )
            .await;
        });
        return true;
    } else if is_storage_reclaim {
        // Built-in storage reclaim rings the storage authority doorbell directly.
        exec_task_id = format!("sched-reclaim:{task_id}:{now_iso}");
        match routes.command("system.reclaim", Map::new(), None).await {
            Ok(val) => {
                did_execute = true;
                counted_executed = true;
                let summary = tofu_scheduler::manager::format_storage_reclaim(&val)
                    .unwrap_or_else(|_| "Storage reclaim requested".to_owned());
                (true, summary)
            }
            Err(error) => {
                exec_status = "error";
                reason_code = "storage_reclaim_failed";
                (false, format!("storage reclaim failed: {}", error.message))
            }
        }
    } else if is_daily_report_backfill {
        // Deterministic native Rust backfill; never send legacy Python names to chat.
        exec_task_id = format!("sched-daily-report:{task_id}:{now_iso}");
        let summary =
            crate::routes::daily_report::backfill_yesterday_if_missing(routes, user_id).await;
        did_execute = true;
        counted_executed = true;
        (true, summary)
    } else if is_proactive_digest {
        exec_task_id = format!("sched-proactive-digest:{task_id}:{now_iso}");
        let (ok, summary) = run_proactive_digest_task(routes, user_id, now_iso, now_unix_ms).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "proactive_digest_failed";
        }
        (ok, summary)
    } else if is_proactive_quiet_release {
        exec_task_id = format!("sched-quiet-release:{task_id}:{now_iso}");
        let (ok, summary) =
            run_proactive_quiet_release_task(routes, user_id, now_iso, now_unix_ms).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "proactive_quiet_release_failed";
        }
        (ok, summary)
    } else if is_provider_probe_daily {
        exec_task_id = format!("sched-provider-probe:{task_id}:{now_iso}");
        let (ok, summary) = run_provider_probe_daily_task(routes, user_id, now_iso).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "provider_probe_failed";
        }
        (ok, summary)
    } else if is_model_intelligence_daily {
        exec_task_id = format!("sched-model-intelligence:{task_id}:{now_iso}");
        let (ok, summary) = run_model_intelligence_daily_task(routes, user_id).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "model_intelligence_failed";
        }
        (ok, summary)
    } else if is_daily_optimizer {
        exec_task_id = format!("sched-daily-optimizer:{task_id}:{now_iso}");
        let (ok, summary) = run_daily_optimizer_task(routes, user_id, now_iso).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "daily_optimizer_failed";
        }
        (ok, summary)
    } else if matches!(task_type, "command" | "shell") && !is_watchdog && !is_portfolio {
        if command_text.is_empty() {
            exec_status = "skipped";
            outcome = "skipped";
            skip_code = "empty_command";
            (false, "Scheduled command task has empty command".to_owned())
        } else {
            exec_task_id = format!("sched-cmd:{task_id}:{now_iso}");
            let (ok, out) =
                run_bounded_scheduler_shell(command_text, &router_home_path, max_runtime).await;
            did_execute = true;
            if ok {
                counted_executed = true;
            } else {
                exec_status = "error";
                reason_code = "command_failed";
            }
            (ok, out)
        }
    } else if !is_watchdog && !is_portfolio && !is_commitment_due && !is_conversational {
        // Fail closed on unknown non-conversational task types instead of leaking
        // raw internal payloads into the Global Router chat.
        exec_status = "skipped";
        outcome = "skipped";
        skip_code = "unsupported_task_type";
        (
            true,
            format!(
                "Unsupported non-conversational scheduled task_type '{task_type}'; skipped chat wake"
            ),
        )
    } else {
        // Optional pre-flight shell condition gate for agent/prompt tasks so
        // unmet conditions skip LLM spend cleanly.
        let condition_cmd = task
            .get("condition_command")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let mut condition_met = true;
        let mut condition_note = String::new();
        if !condition_cmd.is_empty() {
            let (ok, out) = run_bounded_scheduler_shell(condition_cmd, &router_home_path, 30).await;
            let cond_regex = task
                .get("condition_regex")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !cond_regex.is_empty() {
                match regex::Regex::new(cond_regex) {
                    Ok(re) => {
                        condition_met = ok && re.is_match(&out);
                    }
                    Err(err) => {
                        condition_met = false;
                        condition_note = format!("invalid condition_regex: {err}");
                    }
                }
            } else {
                condition_met = ok;
            }
            if !condition_met && condition_note.is_empty() {
                condition_note = "condition_command did not match; skipped agent wake".into();
            }
        }

        if !condition_met {
            exec_status = "skipped";
            outcome = "skipped";
            skip_code = if condition_note.starts_with("invalid condition_regex") {
                "condition_regex_invalid"
            } else {
                "condition_not_met"
            };
            (true, condition_note)
        } else {
            let explicit_target = task
                .get("target_conv_id")
                .or_else(|| task.get("conversation_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mut skip_reason: Option<String> = None;
            let mut skip_reason_code: Option<&'static str> = None;
            let mut structured_brief: Option<String> = None;
            let (target_conv, wake_project) = if is_watchdog {
                wake_reason = "watchdog_review";
                let norm = crate::routes::normalize_project_path(&watchdog_home);
                let digest = crate::routes::sha256_hex(norm.as_bytes());
                let mut q = Map::new();
                q.insert(
                    "namespace".to_owned(),
                    Value::String("project.coordination.binding.v1".to_owned()),
                );
                q.insert("user_id".to_owned(), Value::from(user_id));
                q.insert(
                    "key".to_owned(),
                    Value::String(format!("{user_id}:{digest}")),
                );
                let wd_conv = routes.query("record.get", q).await.ok().and_then(|rec| {
                    rec.get("value")
                        .and_then(|v| v.get("conversationId").or_else(|| v.get("conversation_id")))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
                // Never fall back to Global Router for Watchdog periodic reviews:
                // if Watchdog is not provisioned, skip cleanly.
                match wd_conv {
                    Some(id) => {
                        let (open_signals, last_reviewed_ms, active_convs, stored_review_digest) = tokio::join!(
                            inspect_open_watchdog_signals(routes, user_id),
                            read_watchdog_last_review_ms(routes, user_id),
                            list_active_conversation_ids(routes, user_id),
                            read_watchdog_review_state_digest(routes, user_id),
                        );
                        let already_queued = has_pending_queued_source_prefix(
                            routes,
                            user_id,
                            &id,
                            &format!("sched-wake:{task_id}:"),
                        )
                        .await;
                        let already_running = active_convs.contains(&id);
                        if already_queued || already_running {
                            skip_reason_code = Some(if already_running {
                                "watchdog_review_running"
                            } else {
                                "watchdog_review_queued"
                            });
                            skip_reason = Some(if already_running {
                                "Watchdog review already running; skipped duplicate wake".to_owned()
                            } else {
                                "Watchdog review already queued; skipped duplicate wake".to_owned()
                            });
                            (None, watchdog_home.clone())
                        } else {
                            let board_attention = inspect_board_revival_attention(
                                routes,
                                user_id,
                                &router_home,
                                &watchdog_home,
                                &active_convs,
                            )
                            .await;
                            let actionable_total = board_attention.actionable_count();
                            let recheckable_total = board_attention.recheckable_count();
                            let review_digest =
                                watchdog_review_state_digest(&board_attention, &open_signals);
                            watchdog_state_digest = Some(review_digest.clone());
                            let state_changed =
                                stored_review_digest.as_deref() != Some(review_digest.as_str());
                            let has_new_signals = open_signals.total > 0
                                && !(last_reviewed_ms > 0
                                    && open_signals.newest_seen_ms > 0
                                    && open_signals.newest_seen_ms <= last_reviewed_ms);
                            if stored_review_digest.is_some() && !state_changed {
                                // Same review-state fingerprint as the last stored
                                // observation: never wake Watchdog or duplicate
                                // `watchdog.notices.v1`, but if actionable board
                                // stalls persist unchanged, guarantee a durable
                                // `router.owner.attention.v1` record exists so
                                // the Owner Attention Center surfaces the stall.
                                if actionable_total > 0 {
                                    ensure_stalled_board_owner_attention(
                                        routes,
                                        user_id,
                                        &review_digest,
                                        &board_attention.projects,
                                        now_iso,
                                        now_unix_ms,
                                    )
                                    .await;
                                }
                                skip_reason_code = Some("watchdog_state_unchanged");
                                skip_reason = Some(
                                    "Watchdog review state fingerprint unchanged since last observation; skipped redundant LLM review wake and owner notification"
                                        .to_owned(),
                                );
                                (None, watchdog_home.clone())
                            } else if !has_new_signals && !board_attention.has_attention() {
                                if state_changed {
                                    record_watchdog_review_state(
                                        routes,
                                        user_id,
                                        &review_digest,
                                        actionable_total,
                                        recheckable_total,
                                        now_iso,
                                        now_unix_ms,
                                    )
                                    .await;
                                }
                                skip_reason_code = Some(if open_signals.total == 0 {
                                    "watchdog_no_attention"
                                } else {
                                    "watchdog_signals_already_reviewed"
                                });
                                skip_reason = Some(if open_signals.total == 0 {
                                    "No open watchdog fault signals or actionable pending project boards; skipped LLM review wake"
                                        .to_owned()
                                } else {
                                    "All open watchdog fault signals were already reviewed at or after their latest occurrence and no project boards need revival; skipped redundant LLM review wake"
                                        .to_owned()
                                });
                                (None, watchdog_home.clone())
                            } else {
                                let goal_gap_projects: Vec<&ProjectBoardAttentionItem> =
                                    board_attention
                                        .projects
                                        .iter()
                                        .filter(|p| p.has_goal_gap())
                                        .collect();
                                let board_projects: Vec<&ProjectBoardAttentionItem> =
                                    board_attention
                                        .projects
                                        .iter()
                                        .filter(|p| p.has_board_attention())
                                        .collect();
                                let needs_watchdog_wake =
                                    has_new_signals || !board_projects.is_empty();
                                if needs_watchdog_wake {
                                    if board_attention.has_attention() {
                                        for project in &board_attention.projects {
                                            let mut fields = watchdog_action_fields(
                                                project,
                                                &review_digest,
                                                user_id,
                                            );
                                            fields.insert(
                                                "openSignals".into(),
                                                json!(open_signals.total),
                                            );
                                            fields
                                                .insert("stateDigest".into(), json!(review_digest));
                                            dispatch_events::record(
                                                &routes.logs_dir(),
                                                dispatch_events::WATCHDOG_REVIEW_KIND,
                                                &fields,
                                            );
                                        }
                                        if actionable_total > 0 {
                                            record_watchdog_owner_notice(
                                                routes,
                                                user_id,
                                                &review_digest,
                                                &board_attention.projects,
                                                open_signals.total,
                                                now_iso,
                                                now_unix_ms,
                                            )
                                            .await;
                                        }
                                        let signal_clause = if open_signals.total > 0 {
                                            format!(
                                                "{} open fault signal(s) and ",
                                                open_signals.total
                                            )
                                        } else {
                                            String::new()
                                        };
                                        structured_brief = Some(format!(
                                            "Scheduled Watchdog review: {signal_clause}{} idle project(s) need autonomous revival, goal-gap work or external-condition recheck:\n{}\nCall watchdog_snapshot and conversations_snapshot(active_only=true). For dangling_decision rows (questionId absent from live openQuestions), wake the lead to open a real ask_human card or unblock immediately. For orphaned_dispatch and ready_to_dispatch rows, resume stalled continuation. For recheckable_external_wait rows, wake the lead with a read-only readiness probe so work resumes automatically as soon as the external condition clears. For goal_gap rows (empty/completed board while paper submission readiness is red/amber/unknown or has blocking gaps), wake the project Coordinator with the measured blocking gaps and next actions so it can derive and dispatch the next gap tasks; clearing the task board is not goal completion. Do NOT wake leads solely for terminal_limit (unavailable: true) rows.",
                                            board_attention.projects.len(),
                                            board_attention.summary_lines(),
                                        ));
                                    } else {
                                        structured_brief = Some(format!(
                                            "Scheduled Watchdog review: {} open fault signal(s) detected. Call watchdog_snapshot and conversations_snapshot(active_only=true), drill into stalled/failed threads with conversation_tail, resolve stale/recovered signals, register conversation_watch subscriptions for ongoing recovery, and take or schedule recovery.",
                                            open_signals.total
                                        ));
                                    }
                                    persist_watchdog_state =
                                        Some((review_digest, actionable_total, recheckable_total));
                                    (Some(id), watchdog_home.clone())
                                } else {
                                    // Only paper goal gaps remain: wake each idle project
                                    // Coordinator directly with the measured gaps/next
                                    // actions so it can derive and dispatch the next gap
                                    // tasks without a Watchdog LLM round-trip.
                                    let mut planned: Vec<ScheduledGoalGapWake> = Vec::new();
                                    for project in &goal_gap_projects {
                                        let queued = has_pending_queued_source_prefix(
                                            routes,
                                            user_id,
                                            &project.conversation_id,
                                            &format!("sched-wake:{task_id}:"),
                                        )
                                        .await;
                                        if queued {
                                            continue;
                                        }
                                        let path_digest = crate::routes::sha256_hex(
                                            project.project_path.as_bytes(),
                                        );
                                        planned.push(ScheduledGoalGapWake {
                                            project_path: project.project_path.clone(),
                                            conversation_id: project.conversation_id.clone(),
                                            wake_key: format!(
                                                "sched-wake:{task_id}:{now_iso}:goal-gap:{}",
                                                &path_digest[..12.min(path_digest.len())]
                                            ),
                                            brief: goal_gap_wake_brief(project),
                                        });
                                    }
                                    if planned.is_empty() {
                                        skip_reason_code = Some("goal_gap_wake_queued");
                                        skip_reason = Some(
                                            "Paper goal-gap wake already queued for every unmet bound project; skipped duplicate wake"
                                                .to_owned(),
                                        );
                                        (None, watchdog_home.clone())
                                    } else {
                                        for project in &board_attention.projects {
                                            let mut fields = watchdog_action_fields(
                                                project,
                                                &review_digest,
                                                user_id,
                                            );
                                            fields.insert(
                                                "openSignals".into(),
                                                json!(open_signals.total),
                                            );
                                            fields
                                                .insert("stateDigest".into(), json!(review_digest));
                                            dispatch_events::record(
                                                &routes.logs_dir(),
                                                dispatch_events::WATCHDOG_REVIEW_KIND,
                                                &fields,
                                            );
                                        }
                                        if actionable_total > 0 {
                                            record_watchdog_owner_notice(
                                                routes,
                                                user_id,
                                                &review_digest,
                                                &board_attention.projects,
                                                open_signals.total,
                                                now_iso,
                                                now_unix_ms,
                                            )
                                            .await;
                                        }
                                        let first = planned.remove(0);
                                        wake_reason = "goal_gap";
                                        structured_brief = Some(first.brief.clone());
                                        goal_gap_extra_wakes = planned;
                                        persist_watchdog_state = Some((
                                            review_digest,
                                            actionable_total,
                                            recheckable_total,
                                        ));
                                        (Some(first.conversation_id), first.project_path)
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        skip_reason_code = Some("watchdog_not_provisioned");
                        skip_reason = Some(
                            "Watchdog conversation not provisioned; skipped review wake".to_owned(),
                        );
                        (None, watchdog_home.clone())
                    }
                }
            } else if is_portfolio {
                wake_reason = "portfolio_review";
                let gr_conv =
                    crate::routes::router::global_router_conversation_id(routes, user_id).await;
                match gr_conv {
                    Some(id) => {
                        let active_opps =
                            count_active_portfolio_opportunities(routes, user_id).await;
                        let already_queued = has_pending_queued_source_prefix(
                            routes,
                            user_id,
                            &id,
                            &format!("sched-wake:{task_id}:"),
                        )
                        .await;
                        if already_queued {
                            skip_reason_code = Some("portfolio_review_queued");
                            skip_reason = Some(
                                "Portfolio review already queued; skipped duplicate wake"
                                    .to_owned(),
                            );
                            (None, router_home.clone())
                        } else if active_opps == 0 {
                            skip_reason_code = Some("portfolio_no_opportunities");
                            skip_reason = Some(
                                "No active portfolio opportunities; skipped LLM review wake"
                                    .to_owned(),
                            );
                            (None, router_home.clone())
                        } else {
                            structured_brief = Some(format!(
                                "Scheduled Router portfolio review: {active_opps} active opportunity record(s). Inspect bound projects, open boards, and pending opportunities."
                            ));
                            (Some(id), router_home.clone())
                        }
                    }
                    None => (None, router_home.clone()),
                }
            } else if is_commitment_due {
                wake_reason = "commitment_due";
                let parsed_cmd = serde_json::from_str::<Value>(command_text).ok();
                let conv_from_cmd = parsed_cmd
                    .as_ref()
                    .and_then(|v| {
                        v.get("coordinatorId")
                            .or_else(|| v.get("coordinator_id"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or(explicit_target);
                let project_from_cmd = parsed_cmd
                    .as_ref()
                    .and_then(|v| {
                        v.get("projectPath")
                            .or_else(|| v.get("project_path"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let resolved_project = match (project_from_cmd, &conv_from_cmd) {
                    (Some(p), _) => p,
                    (None, Some(cid)) => resolve_conversation_project_path(routes, user_id, cid)
                        .await
                        .unwrap_or_else(|| router_home.clone()),
                    (None, None) => router_home.clone(),
                };
                structured_brief = Some(format!(
                    "[Coordinator commitment due] A scheduled board commitment is now due for project '{resolved_project}'. Inspect open commitments on your board and take or report the next action."
                ));
                (conv_from_cmd, resolved_project)
            } else if let Some(target_id) = explicit_target {
                wake_reason = "scheduled_target";
                // Preserve the target conversation's own workspace/projectPath so
                // ordinary chats are never hijacked into `global_router_l0`.
                let target_project = resolve_conversation_project_path(routes, user_id, &target_id)
                    .await
                    .or_else(|| task_creator_grant_project_path(task))
                    .unwrap_or_default();
                (Some(target_id), target_project)
            } else {
                (
                    crate::routes::router::global_router_conversation_id(routes, user_id).await,
                    router_home.clone(),
                )
            };

            let is_bound_project = !wake_project.is_empty()
                && wake_project != router_home
                && wake_project != watchdog_home;
            let project_admits = if is_bound_project {
                admits_new_project_work(routes, user_id, &wake_project)
                    .await
                    .unwrap_or(true)
            } else {
                true
            };

            if let Some(reason) = skip_reason {
                exec_status = "skipped";
                outcome = "skipped";
                reason_code = skip_reason_code.unwrap_or(skip_code);
                (true, reason)
            } else if !project_admits {
                exec_status = "skipped";
                outcome = "skipped";
                reason_code = "project_paused_or_archived";
                (
                    true,
                    format!(
                        "Skipped scheduled wake: project '{wake_project}' is paused or archived"
                    ),
                )
            } else if let Some(router_conv) = target_conv {
                let wake_key = format!("sched-wake:{task_id}:{now_iso}");
                logged_target_conv = Some(router_conv.clone());
                logged_wake_key = Some(wake_key.clone());
                exec_task_id = wake_key.clone();
                let brief = if let Some(structured) = structured_brief {
                    structured
                } else if !command_text.is_empty() {
                    command_text.to_owned()
                } else {
                    format!(
                        "Scheduled task '{}' is due.",
                        task.get("name").and_then(Value::as_str).unwrap_or(task_id)
                    )
                };
                let wake_port = Arc::clone(&port);
                let wake_conv = router_conv.clone();
                let wake_project_owned = wake_project.clone();
                let wake_key_owned = wake_key.clone();
                let wake_res = crate::spawn_blocking(move || {
                    wake_port.wake_coordinator(
                        user_id,
                        &wake_project_owned,
                        &wake_conv,
                        &wake_key_owned,
                        &brief,
                    )
                })
                .await;
                match wake_res {
                    Ok(Ok(wake_outcome)) => {
                        reason_code = match wake_outcome {
                            CoordinatorWakeOutcome::Dispatched => "wake_dispatched",
                            CoordinatorWakeOutcome::Steered => "wake_steered",
                            CoordinatorWakeOutcome::Queued => "wake_queued",
                            CoordinatorWakeOutcome::Noop => "wake_noop",
                        };
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            &wake_project,
                            &router_conv,
                            &wake_key,
                            wake_outcome.as_str(),
                            wake_reason,
                            None,
                        );
                        routes.notify_conv_changed(user_id, &router_conv, None, false);
                        let mut extra_failure: Option<String> = None;
                        for extra in goal_gap_extra_wakes.drain(..) {
                            let ScheduledGoalGapWake {
                                project_path,
                                conversation_id,
                                wake_key,
                                brief,
                            } = extra;
                            let wake_port = Arc::clone(&port);
                            let (p, c, k, b) = (
                                project_path.clone(),
                                conversation_id.clone(),
                                wake_key.clone(),
                                brief,
                            );
                            let extra_res = crate::spawn_blocking(move || {
                                wake_port.wake_coordinator(user_id, &p, &c, &k, &b)
                            })
                            .await;
                            match extra_res {
                                Ok(Ok(outcome)) => {
                                    record_coordinator_wake_attempt(
                                        routes,
                                        user_id,
                                        &project_path,
                                        &conversation_id,
                                        &wake_key,
                                        outcome.as_str(),
                                        "goal_gap",
                                        None,
                                    );
                                    routes.notify_conv_changed(
                                        user_id,
                                        &conversation_id,
                                        None,
                                        false,
                                    );
                                }
                                Ok(Err(error)) => {
                                    record_coordinator_wake_attempt(
                                        routes,
                                        user_id,
                                        &project_path,
                                        &conversation_id,
                                        &wake_key,
                                        "error",
                                        "goal_gap",
                                        Some(&error),
                                    );
                                    extra_failure = Some(error);
                                    break;
                                }
                                Err(error) => {
                                    let message = format!("wake task panicked: {error}");
                                    record_coordinator_wake_attempt(
                                        routes,
                                        user_id,
                                        &project_path,
                                        &conversation_id,
                                        &wake_key,
                                        "error",
                                        "goal_gap",
                                        Some(&message),
                                    );
                                    extra_failure = Some(message);
                                    break;
                                }
                            }
                        }
                        if let Some(error) = extra_failure {
                            exec_status = "error";
                            reason_code = "wake_failed";
                            (false, format!("goal-gap wake failed: {error}"))
                        } else {
                            if let Some((digest, actionable, recheckable)) =
                                persist_watchdog_state.take()
                            {
                                record_watchdog_review_state(
                                    routes,
                                    user_id,
                                    &digest,
                                    actionable,
                                    recheckable,
                                    now_iso,
                                    now_unix_ms,
                                )
                                .await;
                            }
                            did_execute = true;
                            counted_executed = true;
                            let label = if !system_key.is_empty() {
                                system_key
                            } else {
                                task_id
                            };
                            (true, format!("Woke {label} on {router_conv}"))
                        }
                    }
                    Ok(Err(error)) => {
                        exec_status = "error";
                        reason_code = "wake_failed";
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            &wake_project,
                            &router_conv,
                            &wake_key,
                            "error",
                            wake_reason,
                            Some(&error),
                        );
                        (false, format!("wake failed: {error}"))
                    }
                    Err(error) => {
                        exec_status = "error";
                        reason_code = "wake_panicked";
                        let message = format!("wake task panicked: {error}");
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            &wake_project,
                            &router_conv,
                            &wake_key,
                            "error",
                            wake_reason,
                            Some(&message),
                        );
                        (false, message)
                    }
                }
            } else {
                exec_status = "error";
                outcome = "skipped";
                reason_code = "no_target_conversation";
                (
                    false,
                    "No target or global router conversation available".to_owned(),
                )
            }
        }
    };
    if exec_status == "skipped" {
        outcome = "skipped";
        if reason_code == "ok" {
            reason_code = skip_code;
        }
    } else if did_execute {
        outcome = "executed";
    } else if exec_status == "error" && reason_code == "ok" {
        reason_code = "failed";
    }
    record_scheduled_task_outcome(
        routes,
        user_id,
        task_id,
        now_iso,
        ScheduledTaskOutcome {
            success,
            result: result_msg,
            exec_status,
            outcome,
            reason_code,
            task_type: task_type.to_owned(),
            occurrence: occurrence_text.clone(),
            target_conv: logged_target_conv,
            wake_key: logged_wake_key,
            exec_task_id,
            did_execute,
            exec_count,
            max_exec,
            is_once,
            state_digest: watchdog_state_digest,
        },
    )
    .await;

    counted_executed
}

/// One claimed scheduled occurrence's outcome, recorded exactly as the sweep
/// records an inline execution: `scheduler.task.record_result` with the run
/// result, then `scheduler.task.update` with the execution metadata.
struct ScheduledTaskOutcome {
    success: bool,
    result: String,
    exec_status: &'static str,
    outcome: &'static str,
    reason_code: &'static str,
    task_type: String,
    occurrence: String,
    target_conv: Option<String>,
    wake_key: Option<String>,
    exec_task_id: String,
    did_execute: bool,
    exec_count: i64,
    max_exec: i64,
    is_once: bool,
    state_digest: Option<String>,
}

async fn record_scheduled_task_outcome(
    routes: &NativeRoutes,
    user_id: i64,
    task_id: &str,
    now_iso: &str,
    outcome: ScheduledTaskOutcome,
) {
    let ScheduledTaskOutcome {
        success,
        result,
        exec_status,
        outcome: base_outcome,
        reason_code,
        task_type,
        occurrence,
        target_conv,
        wake_key,
        exec_task_id,
        did_execute,
        exec_count,
        max_exec,
        is_once,
        state_digest,
    } = outcome;
    let mut record_payload = Map::new();
    record_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    record_payload.insert("user_id".to_owned(), Value::from(user_id));
    record_payload.insert("now".to_owned(), Value::String(now_iso.to_owned()));
    record_payload.insert("success".to_owned(), Value::Bool(success));
    record_payload.insert("result".to_owned(), Value::String(result.clone()));
    let (record_payload, record_cmd_id) = scheduled_task_command_id(
        "scheduler.task.record_result",
        user_id,
        "scheduler.result",
        task_id,
        now_iso,
        record_payload,
    );
    let mut record_error: Option<String> = None;
    if let Err(error) = routes
        .command(
            "scheduler.task.record_result",
            record_payload,
            Some(record_cmd_id),
        )
        .await
    {
        let message = format!("scheduler.task.record_result: {}", error.message);
        eprintln!("tofu-front-host: {message} (task {task_id})");
        record_error = Some(message);
    }

    let next_exec_count = exec_count + i64::from(did_execute);
    let should_retire = is_once || (max_exec > 0 && next_exec_count >= max_exec);
    let mut update_payload = Map::new();
    update_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    update_payload.insert("user_id".to_owned(), Value::from(user_id));
    update_payload.insert("updated_at".to_owned(), Value::String(now_iso.to_owned()));
    update_payload.insert(
        "last_execution_status".to_owned(),
        Value::String(exec_status.to_owned()),
    );
    if !exec_task_id.is_empty() {
        update_payload.insert(
            "last_execution_task_id".to_owned(),
            Value::String(exec_task_id),
        );
    }
    if did_execute {
        update_payload.insert(
            "last_execution_at".to_owned(),
            Value::String(now_iso.to_owned()),
        );
        update_payload.insert("execution_count".to_owned(), Value::from(next_exec_count));
    }
    if should_retire {
        update_payload.insert("enabled".to_owned(), Value::Bool(false));
    }
    let (update_payload, update_cmd_id) = scheduled_task_command_id(
        "scheduler.task.update",
        user_id,
        "scheduler.exec-meta",
        task_id,
        now_iso,
        update_payload,
    );
    if let Err(error) = routes
        .command("scheduler.task.update", update_payload, Some(update_cmd_id))
        .await
    {
        let message = format!("scheduler.task.update: {}", error.message);
        eprintln!("tofu-front-host: {message} (task {task_id})");
        if record_error.is_none() {
            record_error = Some(message);
        }
    }
    let (outcome, reason_code) = if record_error.is_some() {
        ("record-write-failed", "record_write_failed")
    } else {
        (base_outcome, reason_code)
    };
    emit_scheduler_task_record(
        routes,
        user_id,
        task_id,
        &task_type,
        &occurrence,
        outcome,
        reason_code,
        success,
        &result,
        target_conv.as_deref(),
        wake_key.as_deref(),
        record_error.as_deref(),
        state_digest.as_deref(),
    );
}

fn extract_active_owner_id(row: &Value) -> Option<u64> {
    row.get("owner_user_id")
        .or_else(|| row.get("ownerUserId"))
        .or_else(|| row.get("user_id"))
        .or_else(|| row.get("id"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
}

/// Enumerate active positive owner IDs from the storage owner directory
/// (`tenant.user.list`), keeping `primary_owner_id` first and falling back
/// seamlessly to that single owner in single-user mode with zero extra
/// overhead.
pub async fn enumerate_active_owners(
    routes: &NativeRoutes,
    primary_owner_id: Option<u64>,
    uses_sql_sidecar: bool,
) -> Vec<u64> {
    const PAGE_LIMIT: usize = 500;
    let mut owners = Vec::new();
    if let Some(primary) = primary_owner_id.filter(|&id| id > 0) {
        owners.push(primary);
    }
    let mut offset = 0usize;
    loop {
        let mut payload = Map::new();
        payload.insert("limit".to_owned(), json!(PAGE_LIMIT));
        payload.insert("offset".to_owned(), json!(offset));
        payload.insert("status".to_owned(), json!("active"));
        if uses_sql_sidecar {
            let Some(primary) = primary_owner_id.filter(|&id| id > 0) else {
                break;
            };
            payload.insert("user_id".to_owned(), json!(primary));
            payload.insert(
                tofu_contracts::account_read::ADMIN_USER_SCOPE_FIELD.to_owned(),
                json!(tofu_contracts::account_read::AccountReadScope {
                    owner_user_id: primary,
                    access: tofu_contracts::account_read::AccountReadAccess::Admin,
                }),
            );
        }
        let Ok(Value::Array(rows)) = routes
            .query(tofu_contracts::account_read::ADMIN_USER_LIST, payload)
            .await
        else {
            break;
        };
        let count = rows.len();
        for row in &rows {
            if let Some(uid) = extract_active_owner_id(row) {
                if !owners.contains(&uid) {
                    owners.push(uid);
                }
            }
        }
        if count < PAGE_LIMIT {
            break;
        }
        offset = offset.saturating_add(count);
    }
    owners
}

/// Sweep active project dispatch state across multiple owners with strict
/// per-owner isolation so one owner's error never starves another owner.
pub async fn sweep_active_projects_for_owners(
    routes: &NativeRoutes,
    owners: &[i64],
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Vec<(i64, Result<usize, DispatchError>)> {
    let mut outcomes = Vec::with_capacity(owners.len());
    for &owner in owners {
        let outcome = sweep_active_projects(routes, owner, port.clone(), now_ms).await;
        outcomes.push((owner, outcome));
    }
    outcomes
}

/// Spawn the 15 s background liveness Tick for a single owner.
pub fn spawn_sweeper(
    routes: std::sync::Arc<NativeRoutes>,
    user_id: i64,
) -> tokio::task::JoinHandle<()> {
    spawn_multi_owner_sweeper(routes, move || async move { vec![user_id] })
}

/// Spawn the 15 s background liveness Tick across every active owner discovered
/// by `enumerate_owners`. In single-user mode (`owners = [primary]`), runs one
/// sweep pass with zero extra tasks.
pub fn spawn_multi_owner_sweeper<F, Fut>(
    routes: std::sync::Arc<NativeRoutes>,
    enumerate_owners: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Vec<i64>> + Send,
{
    // Without a resident execution owner a sweep could only mutate DAG state
    // it cannot execute. The composition attaches the port; the foundation
    // front host stays quiet instead of churning retries every Tick.
    let Some(port) = routes.dispatch_effects() else {
        return crate::spawn_task(async {});
    };
    crate::spawn_task(async move {
        let mut ticker = tokio::time::interval(DISPATCH_SWEEP_TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let owners = enumerate_owners().await;
            let now = now_millis();
            sweep_owners_tick(&routes, &owners, &port, now).await;
        }
    })
}

/// One liveness tick over every active owner: DAG sweep, due scheduler claim
/// (which spawns execution off-tick), then the stall reaper. A slow due task
/// must never hold this sequential owner walk.
async fn sweep_owners_tick(
    routes: &Arc<NativeRoutes>,
    owners: &[i64],
    port: &Arc<dyn DispatchEffectPort>,
    now: i64,
) {
    for &owner_id in owners {
        if let Err(error) = sweep_active_projects(routes, owner_id, Some(port.clone()), now).await {
            // Liveness must survive one owner/project's corruption; the
            // next Tick retries every owner from its durable state.
            eprintln!(
                "tofu-front-host: project dispatch sweep failed for owner {owner_id}: {}",
                error.message()
            );
        }
        if let Err(error) = sweep_due_router_scheduler_tasks(routes, owner_id, port.clone()).await {
            eprintln!(
                "tofu-front-host: router scheduler sweep failed for owner {owner_id}: {}",
                error.message()
            );
        }
        if let Err(error) =
            worker_stall::sweep_stalled_worker_attempts(routes, owner_id, port.clone(), now).await
        {
            eprintln!(
                "tofu-front-host: stalled worker attempt sweep failed for owner {owner_id}: {}",
                error.message()
            );
        }
        if let Err(error) =
            empty_retry::sweep_empty_settled_worker_retries(routes, owner_id, port.clone(), now)
                .await
        {
            eprintln!(
                "tofu-front-host: empty worker settlement retry sweep failed for owner {owner_id}: {}",
                error.message()
            );
        }
    }
}

/// Resolve the optional `project_path` query parameter for the plural
/// `projects/*` endpoints.
pub fn query_project_path(query: Option<&str>) -> Result<String, DispatchError> {
    query_param(query, "project_path")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| DispatchError::Invalid("project_path query parameter is required".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_project::dag_pump::{compile_dag_plan, NodeInputSpec};

    /// Run one scheduler tick through the production spawn path, awaiting the
    /// detached executions so tests can assert their durable outcomes. Returns
    /// the number of occurrences that executed.
    async fn sweep_due_router_scheduler_tasks_at_settled(
        routes: &Arc<NativeRoutes>,
        user_id: i64,
        port: Arc<dyn DispatchEffectPort>,
        now_iso: &str,
        now_unix_ms: i64,
    ) -> Result<usize, DispatchError> {
        let mut handles = Vec::new();
        sweep_due_router_scheduler_tasks_inner(
            routes,
            user_id,
            port,
            now_iso,
            now_unix_ms,
            Some(&mut handles),
        )
        .await?;
        let mut executed = 0usize;
        for handle in handles {
            if handle.await.unwrap_or(false) {
                executed += 1;
            }
        }
        Ok(executed)
    }
    use tofu_project::topology_tracker::TaskNodeState;
    use tofu_project::write_lease_arbiter::WriteIsolationMode;

    fn node(id: &str, wave: u32) -> DagTaskNode {
        DagTaskNode {
            node_id: id.to_owned(),
            dag_revision: 1,
            spec_fingerprint: "fp".into(),
            source_directive_id: Some("dir:1".into()),
            title: id.into(),
            prompt_spec: "p".into(),
            depends_on: vec![],
            unmet_deps_count: 0,
            wave_index: wave,
            critical_path_weight: 0,
            read_scopes: vec![],
            write_scopes: vec![format!("src/{id}")],
            model: None,
            allow_repo_wide_write: false,
            allow_barrier_dep: false,
            acceptance_checks: vec![],
            resolved_decision_notes: vec![],
            max_retries: 1,
            retry_count: 0,
            state: TaskNodeState::Blocked {
                blocker: tofu_project::topology_tracker::BlockerReason::WaitWorkerSlotQuota {
                    active_workers: 0,
                    max_parallel_slots: 1,
                },
            },
        }
    }

    fn snapshot_with(nodes: Vec<DagTaskNode>, dag_revision: u64) -> DispatchSnapshot {
        let mut snapshot = DispatchSnapshot {
            head_revision: 3,
            dag_revision,
            max_parallel_slots: 2,
            ..Default::default()
        };
        for node in nodes {
            snapshot.nodes.insert(node.node_id.clone(), node);
        }
        snapshot.set_dag_head(dag_revision, 2, 1_000);
        snapshot
    }

    #[test]
    fn active_nodes_follow_the_head_pointer_not_the_whole_history() {
        let snapshot = snapshot_with(vec![node("a", 0), node("b", 0)], 2);
        let mut retired = snapshot.clone();
        retired.nodes.insert("old".into(), node("old", 0));
        assert_eq!(retired.active_nodes().len(), 2);
        assert!(!retired.active_nodes().contains_key("old"));
    }

    #[test]
    fn board_projection_reports_full_saturation_and_isolated_worktrees() {
        let mut snapshot = snapshot_with(vec![node("a", 0), node("b", 1)], 1);
        for node in snapshot.nodes.values_mut() {
            node.state = TaskNodeState::Running {
                worker_conv_id: "conv".into(),
                attempt_id: "attempt".into(),
                isolation: WriteIsolationMode::IsolatedTaskWorktree {
                    lane_branch: "lane".into(),
                },
                started_at_ms: 0,
                lease_expires_at_ms: 10,
                step_count: 0,
                last_tool_name: None,
                touched_files_count: 0,
                last_progress_at_ms: 0,
                progress_units: 0,
            };
        }
        let board = board_value(&snapshot);
        assert_eq!(board["saturation"]["saturationPct"], json!(100));
        assert_eq!(board["saturation"]["isolatedWorktreesActive"], json!(2));
        assert_eq!(board["waves"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn live_decisions_drop_expired_stale_and_terminal_cards() {
        let mut snapshot = snapshot_with(vec![node("a", 0), node("b", 0)], 2);
        let context = project_context_sha256(&snapshot);
        let other_context = format!("{context}-moved");
        let decision = |id: &str, revision: u64, expires: i64, node_id: &str, ctx: &str| {
            let record: StoredRedlineDecision = serde_json::from_value(json!({
                "decisionId": id,
                "ownerId": 1,
                "projectPath": "/p",
                "coordinatorConvId": "c",
                "taskNodeId": node_id,
                "category": "destructive_data_delete",
                "redlineEvidence": "DROP COLUMN x (irreversible)",
                "questionTitle": "Drop?",
                "options": [
                    {"optionId": "keep", "label": "Keep", "impactSummary": "safe"},
                    {"optionId": "drop", "label": "Drop", "impactSummary": "frees"}
                ],
                "timeoutFallback": {"mode": "skip_as_safe_noop", "fallback_note": "kept"},
                "expectedDagRevision": revision,
                "contextSha256": ctx,
                "createdAtMs": 0,
                "state": {"state": "pending_owner", "expires_at_ms": expires,
                          "presenter_surface": "studio_unified_inbox"}
            }))
            .unwrap();
            record
        };
        snapshot.decisions.insert(
            "dec:live".into(),
            decision("dec:live", 2, 5_000, "a", &context),
        );
        snapshot.decisions.insert(
            "dec:expired".into(),
            decision("dec:expired", 2, 1_000, "a", &context),
        );
        snapshot.decisions.insert(
            "dec:stale".into(),
            decision("dec:stale", 1, 5_000, "a", &context),
        );
        snapshot.decisions.insert(
            "dec:ctx".into(),
            decision("dec:ctx", 2, 5_000, "a", &other_context),
        );
        snapshot.nodes.get_mut("b").unwrap().state = TaskNodeState::Succeeded {
            worker_conv_id: "c".into(),
            landed_sha: None,
            completed_at_ms: 1,
            note: None,
        };
        snapshot.decisions.insert(
            "dec:terminal".into(),
            decision("dec:terminal", 2, 5_000, "b", &context),
        );

        let live = live_redline_decisions(&snapshot, 2_000);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].decision_id, "dec:live");
        assert_eq!(live_redline_decisions(&snapshot, 5_000).len(), 0);
    }

    #[test]
    fn dispatch_identity_validation_rejects_path_shaped_ids() {
        assert!(is_dispatch_identity("dir:0123456789abcdef0123456789abcdef"));
        assert!(is_dispatch_identity("rev:00000001"));
        assert!(is_dispatch_identity("w1-ts-a"));
        assert!(!is_dispatch_identity("a/b"));
        assert!(!is_dispatch_identity(""));
        assert!(!is_dispatch_identity("a b"));
    }

    #[test]
    fn compiled_nodes_keep_their_exact_write_scopes_into_the_snapshot() {
        let nodes = compile_dag_plan(
            1,
            Some("dir:1".into()),
            vec![NodeInputSpec {
                node_id: "n1".into(),
                title: "n1".into(),
                prompt_spec: "p".into(),
                depends_on: vec![],
                read_scopes: vec![],
                write_scopes: vec!["./frontend/src/studio/".into()],
                model: Some("worker-model".into()),
                allow_repo_wide_write: false,
                allow_barrier_dep: false,
                acceptance_checks: vec![],
                max_retries: 1,
            }],
        )
        .unwrap();
        assert_eq!(
            nodes["n1"].write_scopes,
            vec!["frontend/src/studio".to_string()]
        );
    }

    struct InMemoryDispatchStore {
        docs: std::sync::Mutex<BTreeMap<(String, String, String), (i64, Value)>>,
        tasks: std::sync::Mutex<Vec<Value>>,
        conversations: std::sync::Mutex<BTreeMap<String, Value>>,
        records: std::sync::Mutex<BTreeMap<(String, String), (i64, Value)>>,
        active_jobs: std::sync::Mutex<Vec<Value>>,
        commands: std::sync::Mutex<Vec<(String, Map<String, Value>)>>,
        model_routing: std::sync::Mutex<Option<Value>>,
        claim_refused: std::sync::atomic::AtomicBool,
        fail_scheduler_writes: std::sync::atomic::AtomicBool,
        fail_record_puts: std::sync::atomic::AtomicBool,
    }

    impl InMemoryDispatchStore {
        fn new() -> Self {
            Self {
                docs: Default::default(),
                tasks: Default::default(),
                conversations: Default::default(),
                records: Default::default(),
                active_jobs: Default::default(),
                commands: Default::default(),
                model_routing: Default::default(),
                claim_refused: Default::default(),
                fail_scheduler_writes: Default::default(),
                fail_record_puts: Default::default(),
            }
        }
    }

    impl crate::routes::ApiStoragePort for InMemoryDispatchStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "project.dispatch.get" => {
                    let project = payload["project_path"].as_str().unwrap_or("").to_owned();
                    let col = payload["collection"].as_str().unwrap_or("").to_owned();
                    let id = payload["id"].as_str().unwrap_or("").to_owned();
                    let guard = self.docs.lock().unwrap();
                    Ok(match guard.get(&(project, col, id)) {
                        Some((ver, val)) => json!({"version": ver, "value": val}),
                        None => Value::Null,
                    })
                }
                "project.dispatch.list" => Ok(json!([])),
                "scheduler.task.list" => Ok(Value::Array(self.tasks.lock().unwrap().clone())),
                "conversation.get" => {
                    let cid = payload["conv_id"].as_str().unwrap_or("");
                    Ok(self
                        .conversations
                        .lock()
                        .unwrap()
                        .get(cid)
                        .cloned()
                        .unwrap_or(Value::Null))
                }
                "record.get" => {
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    Ok(match self.records.lock().unwrap().get(&(ns, key)) {
                        Some((ver, val)) => json!({"version": ver, "value": val}),
                        None => Value::Null,
                    })
                }
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let after_key = payload.get("after_key").and_then(Value::as_str);
                    let limit =
                        payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                    let rows: Vec<Value> = self
                        .records
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|((r_ns, r_key), _)| {
                            r_ns == ns
                                && r_key.starts_with(prefix)
                                && after_key.is_none_or(|ak| r_key.as_str() > ak)
                        })
                        .take(limit)
                        .map(|((_, r_key), (ver, val))| {
                            json!({"key": r_key, "version": ver, "value": val})
                        })
                        .collect();
                    Ok(Value::Array(rows))
                }
                "worker_job.active.list" => {
                    let allowed_kinds: Option<Vec<&str>> = payload
                        .get("task_kinds")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(Value::as_str).collect());
                    let rows: Vec<Value> = self
                        .active_jobs
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|job| {
                            allowed_kinds.as_ref().is_none_or(|kinds| {
                                job.get("taskKind")
                                    .or_else(|| job.get("task_kind"))
                                    .and_then(Value::as_str)
                                    .is_some_and(|k| kinds.contains(&k))
                            })
                        })
                        .cloned()
                        .collect();
                    Ok(Value::Array(rows))
                }
                "queue.list" | "conversation.list" | "model_routing.secret.list" => Ok(json!([])),
                "model_routing.get" => Ok(self
                    .model_routing
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or(Value::Null)),
                "system.metrics" => Ok(json!({ "ok": true, "tables": 12 })),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.commands
                .lock()
                .unwrap()
                .push((operation.to_owned(), payload.clone()));
            match operation {
                "project.dispatch.commit" => {
                    let project = payload["project_path"].as_str().unwrap_or("").to_owned();
                    let owner = payload["user_id"].as_i64().unwrap_or(1);
                    let mut guard = self.docs.lock().unwrap();
                    if let Some(head) = payload.get("head") {
                        let entry = guard
                            .entry((project.clone(), "head".into(), "root".into()))
                            .or_insert_with(|| (0, Value::Null));
                        entry.0 += 1;
                        entry.1 = json!({
                            "owner": owner,
                            "projectPath": project,
                            "state": head,
                        });
                    }
                    if let Some(changes) = payload.get("changes").and_then(Value::as_array) {
                        for change in changes {
                            let col = change["collection"].as_str().unwrap_or("").to_owned();
                            let id = change["id"].as_str().unwrap_or("").to_owned();
                            let entry = guard
                                .entry((project.clone(), col, id))
                                .or_insert_with(|| (0, Value::Null));
                            entry.0 += 1;
                            entry.1 = change["value"].clone();
                        }
                    }
                    Ok(json!({"ok": true}))
                }
                "record.put" => {
                    if self
                        .fail_record_puts
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "injected record.put failure",
                            true,
                            None,
                            None,
                        ));
                    }
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    let mut guard = self.records.lock().unwrap();
                    let next_ver = guard
                        .get(&(ns.clone(), key.clone()))
                        .map_or(1, |(v, _)| v + 1);
                    guard.insert((ns, key), (next_ver, val));
                    Ok(json!({"ok": true, "version": next_ver}))
                }
                "model_routing.commit" => {
                    let doc = payload.get("document").cloned().unwrap_or(Value::Null);
                    let rev = doc.get("revision").and_then(Value::as_i64).unwrap_or(1);
                    *self.model_routing.lock().unwrap() = Some(json!({
                        "revision": rev,
                        "document": doc,
                    }));
                    Ok(json!({"ok": true, "revision": rev}))
                }
                "scheduler.task.claim_due" => Ok(json!({
                    "claimed": !self
                        .claim_refused
                        .load(std::sync::atomic::Ordering::SeqCst)
                })),
                "scheduler.task.record_result" | "scheduler.task.update" => {
                    if self
                        .fail_scheduler_writes
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        Err(RouteStorageError::new(
                            "database_conflict",
                            "injected scheduler write failure",
                            true,
                            None,
                            None,
                        ))
                    } else {
                        Ok(json!({"ok": true}))
                    }
                }
                _ => Ok(json!({"ok": true})),
            }
        }
    }

    /// Delegates to the in-memory store, but a `system.backup` request never
    /// answers: it stands for a native online-backup epoch still running.
    struct PendingBackupStore {
        inner: Arc<InMemoryDispatchStore>,
    }

    impl crate::routes::ApiStoragePort for PendingBackupStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            self.inner.query(operation, payload)
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            self.inner.command(operation, payload, command_id)
        }

        fn command_async<'a>(
            &'a self,
            operation: &'a str,
            payload: &'a Map<String, Value>,
            command_id: Option<&'a str>,
        ) -> Option<
            std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<Value, crate::routes::RouteStorageError>,
                        > + Send
                        + 'a,
                >,
            >,
        > {
            if operation == "system.backup" {
                // Record that the request was issued, then stay unanswered.
                self.inner.command(operation, payload, command_id).ok();
                return Some(Box::pin(std::future::pending()));
            }
            None
        }
    }

    /// The scheduled storage backup's `system.backup` request waits for one
    /// online-backup epoch's outcome, which the native contract bounds by the
    /// recovery point (`nativeOnlineBackup.scheduledWait`): hours, not one
    /// sweep tick. The claimed occurrence therefore runs on its own task: the
    /// sweep returns while the request is still waiting, the request is
    /// dispatched, and the occurrence records its result only when it answers.
    #[tokio::test]
    async fn scheduler_sweep_does_not_hold_the_loop_for_a_running_backup_epoch() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = 9_i64;
        let inner = Arc::new(InMemoryDispatchStore::new());
        *inner.tasks.lock().unwrap() = vec![json!({
            "id": "system-9-storage-backup",
            "user_id": owner,
            "system_key": "storage-backup",
            "name": "Storage Backup",
            "schedule": "* * * * *",
            "task_type": "storage_backup",
            "command": "storage.system.backup",
            "enabled": true
        })];
        let store: Arc<dyn crate::routes::ApiStoragePort> = Arc::new(PendingBackupStore {
            inner: Arc::clone(&inner),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let started = std::time::Instant::now();
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port,
            "2026-12-10T02:00:05",
            1_796_897_100_000,
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the sweep must return while the backup epoch is still running"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if inner
                .commands
                .lock()
                .unwrap()
                .iter()
                .any(|(op, _)| op == "system.backup")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the claimed backup occurrence never issued system.backup"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !inner.commands.lock().unwrap().iter().any(|(op, payload)| {
                op == "scheduler.task.record_result"
                    && payload.get("task_id").and_then(Value::as_str)
                        == Some("system-9-storage-backup")
            }),
            "an unanswered system.backup request must not record an outcome"
        );
    }

    /// Owns the slow-command regression: a claimed shell task runs on its own
    /// task after the synchronous claim, so the sequential owner walk still
    /// completes the next owner's DAG sweep, scheduler sweep, and stall reaper
    /// while the slow command is still running, and still settles its outcome.
    #[tokio::test]
    async fn slow_scheduled_shell_task_does_not_hold_next_owner_dag_and_stall_sweeps() {
        struct RecordingQueriesStore {
            inner: Arc<InMemoryDispatchStore>,
            queries: std::sync::Mutex<Vec<(String, i64)>>,
        }

        impl crate::routes::ApiStoragePort for RecordingQueriesStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                let owner = payload
                    .get("user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or_default();
                self.queries
                    .lock()
                    .unwrap()
                    .push((operation.to_owned(), owner));
                if operation == "scheduler.task.list" {
                    let tasks: Vec<Value> = self
                        .inner
                        .tasks
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|task| task.get("user_id").and_then(Value::as_i64) == Some(owner))
                        .cloned()
                        .collect();
                    return Ok(Value::Array(tasks));
                }
                self.inner.query(operation, payload)
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                self.inner.command(operation, payload, command_id)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let started_marker = tmp.path().join("slow-started");
        let release_marker = tmp.path().join("slow-release");
        let slow_owner = 9_i64;
        let next_owner = 10_i64;
        let inner = Arc::new(InMemoryDispatchStore::new());
        *inner.tasks.lock().unwrap() = vec![
            json!({
                "id": "slow-shell-owner-9",
                "user_id": slow_owner,
                "name": "Slow shell",
                "schedule": "* * * * *",
                "task_type": "command",
                "command": format!(
                    "touch '{}'; while [ ! -f '{}' ]; do sleep 0.05; done",
                    started_marker.display(),
                    release_marker.display()
                ),
                "enabled": true,
                "max_runtime": 5
            }),
            json!({
                "id": "next-owner-prompt",
                "user_id": next_owner,
                "name": "Next owner reminder",
                "schedule": "* * * * *",
                "task_type": "prompt",
                "command": "Check next owner work",
                "target_conv_id": "conv-owner-10",
                "enabled": true
            }),
        ];
        let store = Arc::new(RecordingQueriesStore {
            inner: Arc::clone(&inner),
            queries: Default::default(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path());
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let port_dyn: Arc<dyn DispatchEffectPort> = port.clone();

        let started = std::time::Instant::now();
        sweep_owners_tick(
            &routes,
            &[slow_owner, next_owner],
            &port_dyn,
            1_796_897_100_000,
        )
        .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "slow due shell task held the owner tick for {:?}",
            started.elapsed()
        );

        // The slow task was claimed synchronously in the tick.
        assert!(inner.commands.lock().unwrap().iter().any(|(op, payload)| {
            op == "scheduler.task.claim_due"
                && payload.get("task_id").and_then(Value::as_str) == Some("slow-shell-owner-9")
        }));
        // Wait until the spawned shell is actually running before asserting the
        // next owner already completed its sweeps.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started_marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "spawned slow shell task never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !inner.commands.lock().unwrap().iter().any(|(op, payload)| {
                op == "scheduler.task.record_result"
                    && payload.get("task_id").and_then(Value::as_str) == Some("slow-shell-owner-9")
            }),
            "slow shell task must still be running while the next owner was swept"
        );
        {
            let queries = store.queries.lock().unwrap();
            assert!(
                queries
                    .iter()
                    .any(|(op, owner)| op == "project.dispatch.projects" && *owner == next_owner),
                "DAG sweep did not run for the next owner while the slow task ran: {queries:?}"
            );
            assert!(
                queries
                    .iter()
                    .any(|(op, owner)| op == "record.list" && *owner == next_owner),
                "stall reaper did not run for the next owner while the slow task ran: {queries:?}"
            );
        }
        assert!(
            port.wakes
                .lock()
                .unwrap()
                .iter()
                .any(|(_, conv, _)| conv == "conv-owner-10"),
            "next owner's due scheduler task was not executed while the slow task ran"
        );

        // Releasing the slow command lets its spawned execution record its own
        // outcome exactly as the inline sweep did before.
        std::fs::write(&release_marker, b"go").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (recorded, updated) = {
                let commands = inner.commands.lock().unwrap();
                let recorded = commands.iter().any(|(op, payload)| {
                    op == "scheduler.task.record_result"
                        && payload.get("task_id").and_then(Value::as_str)
                            == Some("slow-shell-owner-9")
                });
                let updated = commands.iter().any(|(op, payload)| {
                    op == "scheduler.task.update"
                        && payload.get("task_id").and_then(Value::as_str)
                            == Some("slow-shell-owner-9")
                });
                (recorded, updated)
            };
            if recorded && updated {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "released slow shell task never recorded its outcome"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    struct RecordingPort {
        spawned: std::sync::Mutex<Vec<String>>,
        wakes: std::sync::Mutex<Vec<(String, String, String)>>,
        wake_error: Option<String>,
        wake_outcome: std::sync::Mutex<CoordinatorWakeOutcome>,
    }

    impl DispatchEffectPort for RecordingPort {
        fn wake_coordinator(
            &self,
            _owner: i64,
            project: &str,
            conversation: &str,
            _key: &str,
            brief: &str,
        ) -> Result<CoordinatorWakeOutcome, String> {
            self.wakes.lock().unwrap().push((
                project.to_owned(),
                conversation.to_owned(),
                brief.to_owned(),
            ));
            if let Some(err) = &self.wake_error {
                return Err(err.clone());
            }
            Ok(*self.wake_outcome.lock().unwrap())
        }

        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &AbortWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            cmd: &SpawnWorkerCommand,
        ) -> Result<(), String> {
            self.spawned.lock().unwrap().push(cmd.node_id.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn replay_effects_never_respawns_deleted_nodes_and_retires_permanent_wake_faults() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let project = "/work/demo";
        let owner = 7i64;
        // Bind project coordinator so `coordinator_conversation_id` resolves.
        let digest = sha256_hex(crate::routes::normalize_project_path(project).as_bytes());
        store.records.lock().unwrap().insert(
            (
                "project.coordination.binding.v1".into(),
                format!("{owner}:{digest}"),
            ),
            (
                1,
                json!({
                    "user_id": owner,
                    "conversationId": "coord-demo",
                    "projectPath": project
                }),
            ),
        );
        store.conversations.lock().unwrap().insert(
            "coord-demo".into(),
            json!({"metadata": {"settings": {"projectPath": project}}}),
        );

        let effect_id = "effects:test-stale-and-fault";
        let effects = TransitionEffects {
            spawn_commands: vec![SpawnWorkerCommand {
                spawn_idempotency_key: "spw:0123456789abcdef0123456789abcdef".into(),
                node_id: "deleted-node".into(),
                dag_revision: 1,
                wave_index: 0,
                isolation: WriteIsolationMode::ReadOnly,
                frozen_task_prompt: "should never run".into(),
                read_scopes: vec![],
                write_scopes: vec![],
                acceptance_checks: vec![],
                model: Some("m".into()),
            }],
            abort_commands: vec![],
            coordinator_wake: Some(CoordinatorWakeSignal::DagAllTerminal {
                dag_revision: 1,
                succeeded_count: 1,
                failed_count: 0,
                cancelled_count: 0,
            }),
        };
        let mut head_state = Map::new();
        head_state.insert(
            "dagPump".into(),
            json!({"dagRevision": 1, "maxParallelSlots": 2, "nodeIds": ["live-node"], "needsSweep": true}),
        );
        head_state.insert("pendingDispatchEffects".into(), json!([effect_id]));
        {
            let mut docs = store.docs.lock().unwrap();
            docs.insert(
                (project.into(), "head".into(), "root".into()),
                (
                    1,
                    json!({"owner": owner, "projectPath": project, "state": head_state}),
                ),
            );
            docs.insert(
                (project.into(), "dispatch_effects".into(), effect_id.into()),
                (1, serde_json::to_value(&effects).unwrap()),
            );
        }

        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: Some("Project coordinator has no selected model".into()),
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let snapshot = load_snapshot(&routes, owner, project).await.unwrap();
        let report =
            runtime::replay_effects(&routes, Some(port.clone()), owner, project, &snapshot).await;

        // Deleted node MUST NOT be respawned (regression test for `.is_none_or` -> `.is_some_and`).
        assert!(port.spawned.lock().unwrap().is_empty());
        // Permanent missing-model coordinator_wake fault MUST be surfaced AND retired from pendingDispatchEffects.
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("retired") && e.contains("no selected model")),
            "{:?}",
            report.errors
        );
        assert!(!report.has_retryable_errors);
        let (_, _, updated_head) = read_head(&routes, owner, project).await.unwrap();
        assert_eq!(updated_head["pendingDispatchEffects"], json!([]));
        assert!(updated_head["lastCoordinatorWakeFault"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("no selected model"));
    }

    #[tokio::test]
    async fn scheduler_sweep_handles_once_target_project_path_poll_lane_paused_gate_and_python_refusal(
    ) {
        let store = Arc::new(InMemoryDispatchStore::new());
        let data_dir =
            std::env::temp_dir().join(format!("tofu-sched-sweep-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&data_dir);
        let owner = 9i64;
        // Ordinary chat conversation (no projectPath -> must NOT be hijacked into router_home).
        store.conversations.lock().unwrap().insert(
            "conv-ordinary".into(),
            json!({"metadata": {"settings": {"model": "m"}}}),
        );
        // Active project conversation.
        store.conversations.lock().unwrap().insert(
            "conv-proj-active".into(),
            json!({"metadata": {"settings": {"model": "m", "projectPath": "/work/active"}}}),
        );
        // Paused project conversation.
        store.conversations.lock().unwrap().insert(
            "conv-proj-paused".into(),
            json!({"metadata": {"settings": {"model": "m", "projectPath": "/work/paused"}}}),
        );
        // Mark `/work/paused` lifecycle as Paused in dispatch head.
        store.docs.lock().unwrap().insert(
            ("/work/paused".into(), "head".into(), "root".into()),
            (
                1,
                json!({
                    "owner": owner,
                    "projectPath": "/work/paused",
                    "state": {
                        "projectLifecycle": {
                            "state": "paused",
                            "revision": 1,
                            "reason": "owner pause",
                            "updatedAtMs": 1000
                        }
                    }
                }),
            ),
        );
        *store.tasks.lock().unwrap() = vec![
            // 1. Due `once:` targeting ordinary chat (must fire once, pass empty project, auto-disable).
            json!({
                "id": "t-once-due",
                "user_id": owner,
                "name": "One-shot reminder",
                "schedule": "once:2026-12-10 10:00",
                "task_type": "prompt",
                "command": "Remind me",
                "target_conv_id": "conv-ordinary",
                "enabled": true,
                "run_count": 0
            }),
            // 2. Future `once:` (must NOT fire yet).
            json!({
                "id": "t-once-future",
                "user_id": owner,
                "name": "Future reminder",
                "schedule": "once:2026-12-10 12:00",
                "task_type": "prompt",
                "command": "Later",
                "target_conv_id": "conv-ordinary",
                "enabled": true,
                "run_count": 0
            }),
            // 3. Due `agent` cron targeting active project (must claim with lane="poll").
            json!({
                "id": "t-agent-active",
                "user_id": owner,
                "name": "Active agent",
                "schedule": "* * * * *",
                "task_type": "agent",
                "command": "Check active project",
                "target_conv_id": "conv-proj-active",
                "enabled": true
            }),
            // 4. Due `agent` cron targeting paused project (must skip wake).
            json!({
                "id": "t-agent-paused",
                "user_id": owner,
                "name": "Paused agent",
                "schedule": "* * * * *",
                "task_type": "agent",
                "command": "Should not wake",
                "target_conv_id": "conv-proj-paused",
                "enabled": true
            }),
            // 5. Due retired `python` task (must refuse cleanly).
            json!({
                "id": "t-python-retired",
                "user_id": owner,
                "name": "Legacy py",
                "schedule": "* * * * *",
                "task_type": "python",
                "command": "print(1)",
                "enabled": true
            }),
        ];

        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:05:00",
            1_796_897_100_000,
        )
        .await
        .unwrap();
        assert_eq!(executed, 2);

        let wakes = port.wakes.lock().unwrap();
        assert_eq!(wakes.len(), 2, "{wakes:?}");
        // 1. Ordinary chat was NOT hijacked into router_home!
        assert_eq!(wakes[0].0, "");
        assert_eq!(wakes[0].1, "conv-ordinary");
        // 2. Active project got its own projectPath; paused project was NOT woken!
        assert_eq!(wakes[1].0, "/work/active");
        assert_eq!(wakes[1].1, "conv-proj-active");
        assert!(!wakes.iter().any(|(_, c, _)| c == "conv-proj-paused"));

        let cmds = store.commands.lock().unwrap();
        // Verify `agent` task claimed on `"poll"` lane, `prompt` on `"run"` lane.
        let agent_claim = cmds
            .iter()
            .find(|(op, p)| op == "scheduler.task.claim_due" && p["task_id"] == "t-agent-active")
            .expect("agent claim recorded");
        assert_eq!(agent_claim.1["lane"], "poll");
        let once_claim = cmds
            .iter()
            .find(|(op, p)| op == "scheduler.task.claim_due" && p["task_id"] == "t-once-due")
            .expect("once claim recorded");
        assert_eq!(once_claim.1["lane"], "run");
        // Verify `once:` task was auto-disabled and execution metadata persisted.
        let once_update = cmds
            .iter()
            .find(|(op, p)| op == "scheduler.task.update" && p["task_id"] == "t-once-due")
            .expect("once update recorded");
        assert_eq!(once_update.1["enabled"], false);
        assert_eq!(once_update.1["last_execution_status"], "ok");
        assert!(once_update.1["last_execution_task_id"]
            .as_str()
            .is_some_and(|s| s.starts_with("sched-wake:t-once-due:")));
        // Verify paused project task recorded `"skipped"` status.
        let paused_update = cmds
            .iter()
            .find(|(op, p)| op == "scheduler.task.update" && p["task_id"] == "t-agent-paused")
            .expect("paused update recorded");
        assert_eq!(paused_update.1["last_execution_status"], "skipped");
        // Verify retired `python` task recorded failure cleanly.
        let py_result = cmds
            .iter()
            .find(|(op, p)| {
                op == "scheduler.task.record_result" && p["task_id"] == "t-python-retired"
            })
            .expect("python refusal recorded");
        assert_eq!(py_result.1["success"], false);
        assert!(py_result.1["result"]
            .as_str()
            .unwrap_or("")
            .contains("retired"));
        // Verify future `once:` never claimed.
        assert!(!cmds
            .iter()
            .any(|(op, p)| op == "scheduler.task.claim_due" && p["task_id"] == "t-once-future"));

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn builtin_maintenance_tasks_execute_natively_and_never_wake_chat() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let owner = 11i64;
        let data_dir = std::env::temp_dir().join(format!(
            "tofu-builtin-maint-test-{}",
            crate::routes::random_hex(6).unwrap()
        ));
        let bound_project = data_dir.join("bound_proj");
        std::fs::create_dir_all(&bound_project).unwrap();
        let proj_store = tofu_memory::project_memory::ProjectMemoryStore::new(&bound_project);
        proj_store.ensure_initialized().unwrap();

        // Seed OpenRouter disk cache so `model_intelligence_daily` fills missing list pricing.
        let or_dir = data_dir.join("openrouter");
        std::fs::create_dir_all(&or_dir).unwrap();
        let or_cache = or_dir.join("models.json");
        std::fs::write(
            &or_cache,
            serde_json::to_vec(&json!({
                "fetched_at": crate::routes::now_seconds(),
                "models": [{
                    "or_id": "acme/custom-mini",
                    "or_author": "acme",
                    "or_slug": "custom-mini",
                    "input": 0.15,
                    "output": 0.60,
                    "cache_read": 0.075,
                    "positive": true
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        *store.model_routing.lock().unwrap() = Some(json!({
            "revision": 3,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "revision": 3,
                "providers": [{ "id": "openai", "enabled": true }],
                "deployments": [{ "id": "dep-1", "provider": "openai", "enabled": true }],
                "models": [{
                    "id": "acme::custom-mini",
                    "creator_id": "acme",
                    "model_id": "custom-mini",
                    "name": "Acme Custom Mini"
                }]
            }
        }));

        // Seed owner question, watchdog signal, quiet-hours held relay, and project binding.
        {
            let mut recs = store.records.lock().unwrap();
            recs.insert(
                (
                    "router.proactive.questions.v1".into(),
                    format!("{owner}:q1"),
                ),
                (
                    1,
                    json!({
                        "owner": owner,
                        "status": "open",
                        "question": "Approve staging migration?",
                        "blocking": true,
                        "createdAt": 1_796_890_000_000i64,
                        "coordinatorId": "coord-1"
                    }),
                ),
            );
            recs.insert(
                ("watchdog.signals.v1".into(), "sig:m1".into()),
                (
                    1,
                    json!({
                        "id": "sig:m1",
                        "status": "open",
                        "createdAt": 1_796_890_000_000i64,
                        "error": { "kind": "provider_timeout" },
                        "subject": { "conversationId": "c-1", "role": "worker" }
                    }),
                ),
            );
            recs.insert(
                ("router.proactive.held.v1".into(), format!("{owner}:held-1")),
                (
                    1,
                    json!({
                        "kind": "question",
                        "held_at": 1_796_890_000_000i64,
                        "released": false,
                        "payload": {
                            "question": "Ship hotfix?",
                            "blocking": false
                        }
                    }),
                ),
            );
            recs.insert(
                (
                    "project.coordination.binding.v1".into(),
                    format!("{owner}:proj-bind-1"),
                ),
                (
                    1,
                    json!({
                        "projectPath": bound_project.to_string_lossy(),
                        "conversationId": "coord-1"
                    }),
                ),
            );
        }

        *store.tasks.lock().unwrap() = vec![
            json!({
                "id": "sys-proactive-digest",
                "user_id": owner,
                "system_key": "proactive-digest",
                "name": "Proactive Digest",
                "schedule": "* * * * *",
                "task_type": "proactive_digest",
                "command": "Deterministic daily digest",
                "enabled": true
            }),
            json!({
                "id": "sys-quiet-release",
                "user_id": owner,
                "system_key": "proactive-quiet-release",
                "name": "Quiet-Hours Release",
                "schedule": "* * * * *",
                "task_type": "proactive_quiet_release",
                "command": "Release held relays",
                "enabled": true
            }),
            json!({
                "id": "sys-provider-probe",
                "user_id": owner,
                "system_key": "daily-provider-probe",
                "name": "Daily Provider Detection",
                "schedule": "* * * * *",
                "task_type": "provider_probe_daily",
                "command": "Probe configured providers",
                "enabled": true
            }),
            json!({
                "id": "sys-model-intel",
                "user_id": owner,
                "system_key": "model-intelligence-update",
                "name": "Model Intelligence Update",
                "schedule": "* * * * *",
                "task_type": "model_intelligence_daily",
                "command": "Refresh model pricing and scores",
                "enabled": true
            }),
            json!({
                "id": "sys-daily-optimizer",
                "user_id": owner,
                "system_key": "daily-optimizer",
                "name": "Daily Optimizer",
                "schedule": "* * * * *",
                "task_type": "daily_optimizer",
                "command": "Storage and memory hygiene",
                "enabled": true
            }),
        ];

        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });

        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:05:00",
            1_796_897_100_000,
        )
        .await
        .unwrap();

        assert_eq!(executed, 5, "all 5 built-in maintenance tasks must execute");
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "built-in maintenance tasks must NEVER wake chat"
        );

        // Verify durable receipts persisted for each runner.
        {
            let recs = store.records.lock().unwrap();
            let digest = recs
                .get(&(
                    "router.proactive.digest.v1".into(),
                    format!("{owner}:2026-12-10"),
                ))
                .expect("proactive digest record must be written");
            assert_eq!(digest.1["questionCount"], 1);
            assert_eq!(digest.1["faultCount"], 1);
            assert_eq!(digest.1["empty"], false);

            let held = recs
                .get(&("router.proactive.held.v1".into(), format!("{owner}:held-1")))
                .expect("held record must remain updated");
            assert_eq!(held.1["released"], true);
            let release_receipt = recs
                .get(&(
                    "router.proactive.quiet_release.v1".into(),
                    format!("{owner}:2026-12-10T10:05:00"),
                ))
                .expect("quiet-release receipt must be written");
            assert_eq!(release_receipt.1["count"], 1);

            let probe = recs
                .get(&(
                    "model_routing.probe_audit.v1".into(),
                    format!("{owner}:latest"),
                ))
                .expect("provider probe audit must be written");
            assert_eq!(probe.1["providersTotal"], 1);
            assert_eq!(probe.1["deploymentsTotal"], 1);

            let opt = recs
                .get(&(
                    "system.daily_optimizer.v1".into(),
                    format!("{owner}:latest"),
                ))
                .expect("daily optimizer receipt must be written");
            assert_eq!(opt.1["projectsChecked"], 1);
            assert_eq!(opt.1["metricsObserved"], true);
        }

        // Verify every task recorded `last_execution_status == "ok"` (not `"skipped"`).
        let cmds = store.commands.lock().unwrap();
        for task_id in [
            "sys-proactive-digest",
            "sys-quiet-release",
            "sys-provider-probe",
            "sys-model-intel",
            "sys-daily-optimizer",
        ] {
            let update = cmds
                .iter()
                .find(|(op, p)| {
                    op == "scheduler.task.update"
                        && p.get("task_id").and_then(Value::as_str) == Some(task_id)
                })
                .unwrap_or_else(|| panic!("missing scheduler.task.update for {task_id}"));
            assert_eq!(
                update.1["last_execution_status"], "ok",
                "task {task_id} must record ok, got {:?}",
                update.1
            );
        }

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn scheduler_sweep_dispatches_builtins_natively_and_never_pollutes_global_router() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let data_dir =
            std::env::temp_dir().join(format!("tofu-sched-builtins-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&data_dir);
        let owner = 9i64;
        let router_home = crate::routes::resolve_realpath_lexical(
            &data_dir.join("router").join(owner.to_string()),
        );
        let watchdog_home =
            crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
        let router_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
        );
        let wd_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
        );
        store.records.lock().unwrap().insert(
            (
                "project.coordination.binding.v1".into(),
                format!("{owner}:{router_digest}"),
            ),
            (
                1,
                json!({
                    "conversationId": "coordinator-global",
                    "projectPath": router_home.to_string_lossy(),
                }),
            ),
        );
        store.records.lock().unwrap().insert(
            (
                "project.coordination.binding.v1".into(),
                format!("{owner}:{wd_digest}"),
            ),
            (
                1,
                json!({
                    "conversationId": "coordinator-watchdog",
                    "projectPath": watchdog_home.to_string_lossy(),
                }),
            ),
        );
        *store.tasks.lock().unwrap() = vec![
            json!({
                "id": "system-9-daily-report-backfill",
                "user_id": owner,
                "system_key": "daily-report-backfill",
                "name": "Daily Report Backfill",
                "schedule": "* * * * *",
                "task_type": "daily_report_backfill",
                "command": "lib.daily_report._backfill_yesterday_if_missing()",
                "enabled": true
            }),
            json!({
                "id": "system-9-storage-backup",
                "user_id": owner,
                "system_key": "storage-backup",
                "name": "Storage Backup",
                "schedule": "* * * * *",
                "task_type": "storage_backup",
                "command": "storage.system.backup",
                "enabled": true
            }),
            json!({
                "id": "system-9-storage-reclaim",
                "user_id": owner,
                "system_key": "storage-reclaim",
                "name": "Storage Reclaim",
                "schedule": "* * * * *",
                "task_type": "storage_reclaim",
                "command": "storage.system.reclaim",
                "enabled": true
            }),
            json!({
                "id": "system-9-provider-probe",
                "user_id": owner,
                "system_key": "daily-provider-probe",
                "name": "Daily Provider Detection",
                "schedule": "* * * * *",
                "task_type": "provider_probe_daily",
                "command": "Fresh detection and recommended grant removal",
                "enabled": true
            }),
            json!({
                "id": "system-9-router-watchdog-review",
                "user_id": owner,
                "system_key": "router-watchdog-review",
                "name": "Watchdog review",
                "schedule": "* * * * *",
                "task_type": "router_watchdog_review",
                "command": "Periodic Router Watchdog review (docs/ROUTER.md R7). Informational: docstring",
                "enabled": true
            }),
            json!({
                "id": "system-9-router-portfolio-review",
                "user_id": owner,
                "system_key": "router-portfolio-review",
                "name": "Portfolio review",
                "schedule": "* * * * *",
                "task_type": "router_portfolio_review",
                "command": "Deterministic portfolio review (docs/ROUTER.md R10): docstring",
                "enabled": true
            }),
            json!({
                "id": "commitment-due-1",
                "user_id": owner,
                "name": "Coordinator commitment due",
                "schedule": "once:2026-12-10 10:00",
                "task_type": "coordinator_commitment_due",
                "command": "{\"bindingRevision\":1,\"coordinatorId\":\"coordinator-global\",\"owner\":9,\"projectPath\":\"/work/p\"}",
                "target_conv_id": "coordinator-global",
                "enabled": true,
                "run_count": 0
            }),
        ];

        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:05:00",
            1_796_897_100_000,
        )
        .await
        .unwrap();

        {
            let wakes = port.wakes.lock().unwrap();
            // ONLY the structured commitment-due notice may wake a conversation —
            // zero built-ins (`daily_report_backfill`, `storage_backup`, `storage_reclaim`,
            // `provider_probe_daily`) and zero quiet watchdog/portfolio reviews may wake chat!
            assert_eq!(wakes.len(), 1, "{wakes:?}");
            assert_eq!(wakes[0].1, "coordinator-global");
            assert!(
                wakes[0].2.contains("[Coordinator commitment due]")
                    && !wakes[0].2.contains("bindingRevision")
                    && !wakes[0].2.contains("_backfill_yesterday_if_missing"),
                "unexpected wake brief: {:?}",
                wakes[0].2
            );
        }

        // Verify storage_backup and storage_reclaim ran native storage commands
        // directly. The backup waits for its epoch on its own task, so wait for
        // the occurrence it dispatched to issue the command.
        let wait = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if store
                .commands
                .lock()
                .unwrap()
                .iter()
                .any(|(op, _)| op == "system.backup")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < wait,
                "the claimed storage backup occurrence never issued system.backup"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        {
            let cmds = store.commands.lock().unwrap();
            assert!(cmds.iter().any(|(op, _)| op == "system.backup"));
            assert!(cmds.iter().any(|(op, _)| op == "system.reclaim"));
        }

        // Now add an open watchdog fault signal and verify Watchdog wakes with a
        // structured prompt (NEVER the informational docstring and NEVER Global Router).
        store.records.lock().unwrap().insert(
            ("watchdog.signals.v1".into(), "sig:fault-1".into()),
            (1, json!({"id": "sig:fault-1", "status": "open"})),
        );
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:06:00",
            1_796_897_160_000,
        )
        .await
        .unwrap();
        let wd_wakes_before_active = {
            let wakes = port.wakes.lock().unwrap();
            let wd_wake = wakes
                .iter()
                .find(|(_, conv, _)| conv == "coordinator-watchdog")
                .expect("watchdog must wake when an open fault signal exists");
            assert!(
                wd_wake.2.contains("1 open fault signal")
                    && !wd_wake.2.contains("Informational: docstring"),
                "unexpected watchdog wake brief: {:?}",
                wd_wake.2
            );
            let count = wakes
                .iter()
                .filter(|(_, conv, _)| conv == "coordinator-watchdog")
                .count();
            assert_eq!(count, 1);
            count
        };

        // When Watchdog already has an active running `conversation-attempt` job,
        // periodic review sweep must NOT enqueue a duplicate overlapping wake!
        store.active_jobs.lock().unwrap().push(json!({
            "taskId": "conversation-attempt:wd-live-1",
            "taskKind": "conversation-attempt",
            "status": "running",
            "payload": {"conversationId": "coordinator-watchdog"},
        }));
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:07:00",
            1_796_897_220_000,
        )
        .await
        .unwrap();
        let wd_wakes_after_active = port
            .wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count();
        assert_eq!(
            wd_wakes_after_active, wd_wakes_before_active,
            "watchdog periodic review must skip while watchdog already has an active running job"
        );

        // Once Watchdog finishes a review (watermark >= newest signal `last_seen_ms`)
        // and no active job remains, periodic sweep must NOT re-wake Watchdog until
        // a newer or recurred fault signal arrives (change-driven invalidation).
        store.active_jobs.lock().unwrap().clear();
        store.records.lock().unwrap().insert(
            ("watchdog.signals.v1".into(), "sig:fault-1".into()),
            (
                2,
                json!({"id": "sig:fault-1", "status": "open", "last_seen_ms": 1_796_897_160_000u64}),
            ),
        );
        store.records.lock().unwrap().insert(
            ("watchdog.meta.v1".into(), format!("{owner}:last_review")),
            (
                1,
                json!({"owner": owner, "reviewed_at_ms": 1_796_897_200_000u64}),
            ),
        );
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:08:00",
            1_796_897_280_000,
        )
        .await
        .unwrap();
        let wd_wakes_after_watermark = port
            .wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count();
        assert_eq!(
            wd_wakes_after_watermark, wd_wakes_before_active,
            "watchdog periodic review must skip when no signal is newer than the last review watermark"
        );

        // A newer fault signal occurrence (`last_seen_ms > reviewed_at_ms`) must
        // immediately re-enable the next Watchdog wake.
        store.records.lock().unwrap().insert(
            ("watchdog.signals.v1".into(), "sig:fault-2".into()),
            (
                1,
                json!({"id": "sig:fault-2", "status": "open", "last_seen_ms": 1_796_897_300_000u64}),
            ),
        );
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:09:00",
            1_796_897_340_000,
        )
        .await
        .unwrap();
        let wd_wakes_after_new_signal = port
            .wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count();
        assert_eq!(
            wd_wakes_after_new_signal,
            wd_wakes_before_active + 1,
            "watchdog periodic review must wake immediately when a newer signal arrives"
        );

        // Board revival attention test: clear all fault signals and verify that
        // (1) terminal limits + genuinely live open owner decisions do NOT wake Watchdog,
        // (2) dangling_decision + orphaned pending active_dispatch + actionable
        //     needs_external_resource DO wake Watchdog even with 0 fault signals,
        // (3) a currently busy coordinator is skipped cleanly.
        {
            let mut recs = store.records.lock().unwrap();
            recs.retain(|(ns, _), _| {
                ns != "watchdog.signals.v1" && ns != "router.watchdog.open.v1"
            });
            let proj_clean = "/tmp/wd_board_clean";
            let clean_bkey = format!(
                "{owner}:{}",
                crate::routes::sha256_hex(proj_clean.as_bytes())
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), clean_bkey),
                (
                    1,
                    json!({
                        "user_id": owner,
                        "projectPath": proj_clean,
                        "conversationId": "coord-clean",
                        "availability": "available"
                    }),
                ),
            );
            recs.insert(
                (
                    crate::routes::router::QUESTIONS_NAMESPACE.into(),
                    format!("{owner}:q-live-1"),
                ),
                (
                    1,
                    json!({
                        "owner": owner,
                        "coordinatorId": "coord-clean",
                        "guidanceId": "q-live-1",
                        "status": "open",
                        "question": "Approve rollout?"
                    }),
                ),
            );
            let clean_pkey =
                tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, proj_clean);
            recs.insert(
                ("project.coordinator.progress.v1".into(), clean_pkey),
                (
                    1,
                    json!({
                        "board": {
                            "revision": 1,
                            "updatedAt": 1_796_897_300_000i64,
                            "summary": "Waiting on live question and terminal limit",
                            "tasks": [
                                {
                                    "title": "Await owner reply",
                                    "status": "pending",
                                    "blocker": { "kind": "needs_owner_decision", "questionId": "q-live-1", "question": "Approve rollout?" }
                                },
                                {
                                    "title": "Unsupported cluster tier",
                                    "status": "pending",
                                    "blocker": { "kind": "needs_external_resource", "resource": "H200", "check": "nvidia-smi", "unavailable": true, "limit": "Hardware not provisioned" }
                                },
                                {
                                    "title": "Owner chooses arming flag",
                                    "status": "pending",
                                    "blocker": { "kind": "needs_external_resource", "resource": "Owner 选择 arming 旗标", "check": "owner 在本对话的答复", "ownerAction": "在本对话回答：选 `--pad fixed` 还是 `--pad-width N`" }
                                }
                            ]
                        }
                    }),
                ),
            );
        }
        let wd_wakes_before_clean_board = port
            .wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count();
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:10:00",
            1_796_897_400_000,
        )
        .await
        .unwrap();
        let wd_wakes_after_clean_board = port
            .wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count();
        assert_eq!(
            wd_wakes_after_clean_board, wd_wakes_before_clean_board,
            "live owner decisions, terminal limits, and owner-reply waits mislabeled as external resources must NOT wake Watchdog"
        );

        // Seed an idle project with dangling_decision + orphaned pending dispatch + actionable external wait.
        {
            let mut recs = store.records.lock().unwrap();
            let proj_stalled = "/tmp/wd_board_stalled";
            let stalled_bkey = format!(
                "{owner}:{}",
                crate::routes::sha256_hex(proj_stalled.as_bytes())
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), stalled_bkey),
                (
                    1,
                    json!({
                        "user_id": owner,
                        "projectPath": proj_stalled,
                        "conversationId": "coord-stalled",
                        "availability": "available"
                    }),
                ),
            );
            let stalled_pkey =
                tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, proj_stalled);
            recs.insert(
                ("project.coordinator.progress.v1".into(), stalled_pkey),
                (
                    1,
                    json!({
                        "board": {
                            "revision": 2,
                            "updatedAt": 1_796_897_350_000i64,
                            "summary": "Three stranded pending rows",
                            "tasks": [
                                {
                                    "title": "Dangling decision row",
                                    "status": "pending",
                                    "blocker": { "kind": "needs_owner_decision", "questionId": "fabricated-qid", "question": "Pick option" }
                                },
                                {
                                    "title": "Orphaned pending dispatch",
                                    "status": "pending",
                                    "blocker": { "kind": "active_dispatch", "assignmentId": "asgn-dead-99" }
                                },
                                {
                                    "title": "Wait for GPU slot",
                                    "status": "pending",
                                    "blocker": { "kind": "needs_external_resource", "resource": "GPU 0", "check": "nvidia-smi free > 40GB" }
                                },
                                {
                                    "title": "Owner chooses arming flag",
                                    "status": "pending",
                                    "blocker": { "kind": "needs_external_resource", "resource": "Owner 选择 arming 旗标", "check": "owner 在本对话的答复", "ownerAction": "在本对话回答：选 `--pad fixed` 还是 `--pad-width N`" }
                                }
                            ]
                        }
                    }),
                ),
            );
        }
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:11:00",
            1_796_897_460_000,
        )
        .await
        .unwrap();
        {
            let wakes = port.wakes.lock().unwrap();
            let wd_wakes: Vec<_> = wakes
                .iter()
                .filter(|(_, conv, _)| conv == "coordinator-watchdog")
                .collect();
            assert_eq!(
                wd_wakes.len(),
                wd_wakes_before_clean_board + 1,
                "watchdog periodic review must wake for dangling_decision / orphaned_dispatch / recheckable_external_wait even with 0 fault signals"
            );
            let brief = &wd_wakes.last().unwrap().2;
            assert!(brief.contains("/tmp/wd_board_stalled"), "brief: {brief}");
            assert!(brief.contains("1 dangling_decision"), "brief: {brief}");
            assert!(brief.contains("1 orphaned_dispatch"), "brief: {brief}");
            assert!(
                brief.contains("1 recheckable_external_wait"),
                "brief: {brief}"
            );
        }

        // If `coord-stalled` is currently busy, Watchdog must NOT wake for it.
        store.active_jobs.lock().unwrap().push(json!({
            "taskId": "conversation-attempt:stalled-busy-1",
            "taskKind": "conversation-attempt",
            "status": "running",
            "payload": {"conversationId": "coord-stalled"},
        }));
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:12:00",
            1_796_897_520_000,
        )
        .await
        .unwrap();
        let wd_wakes_while_lead_busy = port
            .wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count();
        assert_eq!(
            wd_wakes_while_lead_busy,
            wd_wakes_before_clean_board + 1,
            "busy coordinator must not trigger Watchdog board-revival wake"
        );

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn load_snapshot_eliminates_n_plus_1_rpc_storm_and_matches_reference() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tofu_channels_router::router::decision_gate::{
            DecisionOption, MemoStatus, PresenterSurface, RedlineCategory,
        };
        use tofu_channels_router::router::scoped_directive::DirectiveOriginKind;

        struct CountingDispatchStore {
            heads: std::sync::Mutex<BTreeMap<(i64, String), (i64, Value)>>,
            docs: std::sync::Mutex<BTreeMap<String, (i64, Value)>>,
            rpc_calls: AtomicUsize,
            get_calls: AtomicUsize,
            list_calls: AtomicUsize,
            query_many_calls: AtomicUsize,
            honor_include_value: AtomicBool,
        }

        impl CountingDispatchStore {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    heads: Default::default(),
                    docs: Default::default(),
                    rpc_calls: AtomicUsize::new(0),
                    get_calls: AtomicUsize::new(0),
                    list_calls: AtomicUsize::new(0),
                    query_many_calls: AtomicUsize::new(0),
                    honor_include_value: AtomicBool::new(true),
                })
            }

            fn reset_counts(&self) {
                self.rpc_calls.store(0, Ordering::SeqCst);
                self.get_calls.store(0, Ordering::SeqCst);
                self.list_calls.store(0, Ordering::SeqCst);
                self.query_many_calls.store(0, Ordering::SeqCst);
            }

            fn eval_one(&self, operation: &str, payload: &Map<String, Value>) -> Value {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
                let project = payload
                    .get("project_path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match operation {
                    "project.dispatch.get" => {
                        let col = payload
                            .get("collection")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                        if col == "head" {
                            return match self
                                .heads
                                .lock()
                                .unwrap()
                                .get(&(owner, project.to_owned()))
                            {
                                Some((ver, val)) => json!({"version": ver, "value": val}),
                                None => Value::Null,
                            };
                        }
                        let full_key =
                            format!("{}{}", document_key_prefix(owner, project, col), id);
                        match self.docs.lock().unwrap().get(&full_key) {
                            Some((ver, val)) => json!({"version": ver, "value": val}),
                            None => Value::Null,
                        }
                    }
                    "project.dispatch.list" => {
                        let col = payload
                            .get("collection")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let prefix_arg =
                            payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                        let after = payload
                            .get("after_key")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let limit = payload
                            .get("limit")
                            .and_then(Value::as_u64)
                            .unwrap_or(PAGE_ROWS as u64)
                            as usize;
                        let include_value = self.honor_include_value.load(Ordering::SeqCst)
                            && payload
                                .get("include_value")
                                .and_then(Value::as_bool)
                                .unwrap_or(col == "indexes");
                        let full_prefix =
                            format!("{}{}", document_key_prefix(owner, project, col), prefix_arg);
                        let rows: Vec<Value> = self
                            .docs
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|(k, _)| {
                                k.starts_with(&full_prefix)
                                    && (after.is_empty() || k.as_str() > after)
                            })
                            .take(limit)
                            .map(|(k, (ver, val))| {
                                if include_value {
                                    json!({"key": k, "version": ver, "value": val, "updated_at_ms": 1})
                                } else {
                                    json!({"key": k, "version": ver, "updated_at_ms": 1})
                                }
                            })
                            .collect();
                        Value::Array(rows)
                    }
                    _ => Value::Null,
                }
            }
        }

        impl crate::routes::ApiStoragePort for CountingDispatchStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                self.rpc_calls.fetch_add(1, Ordering::SeqCst);
                if operation == "project.dispatch.get" {
                    self.get_calls.fetch_add(1, Ordering::SeqCst);
                } else if operation == "project.dispatch.list" {
                    self.list_calls.fetch_add(1, Ordering::SeqCst);
                }
                Ok(self.eval_one(operation, payload))
            }

            fn query_many(
                &self,
                operation: &str,
                payloads: Vec<Map<String, Value>>,
            ) -> Result<Vec<Value>, RouteStorageError> {
                self.rpc_calls.fetch_add(1, Ordering::SeqCst);
                self.query_many_calls.fetch_add(1, Ordering::SeqCst);
                Ok(payloads
                    .iter()
                    .map(|p| self.eval_one(operation, p))
                    .collect())
            }

            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({"ok": true}))
            }
        }

        let owner = 7i64;
        let project = "/work/rpc-storm-bench";
        let store = CountingDispatchStore::new();

        // Seed 20 task_nodes + 5 decisions + 5 memos + 5 directives = 35 child docs.
        let mut expected_nodes = BTreeMap::new();
        let mut node_ids = Vec::new();
        for i in 0..20 {
            let id = format!("node-{i:02}");
            node_ids.push(id.clone());
            let node = DagTaskNode {
                node_id: id.clone(),
                dag_revision: 3,
                spec_fingerprint: format!("fp-{i:02}"),
                source_directive_id: Some("dir:00000000000000000000000000000000".to_owned()),
                title: format!("Task {i}"),
                prompt_spec: format!("Execute step {i}"),
                depends_on: Vec::new(),
                unmet_deps_count: 0,
                wave_index: 0,
                critical_path_weight: 1,
                read_scopes: Vec::new(),
                write_scopes: vec![format!("src/mod_{i}")],
                model: None,
                allow_repo_wide_write: false,
                allow_barrier_dep: false,
                acceptance_checks: Vec::new(),
                resolved_decision_notes: Vec::new(),
                max_retries: 1,
                retry_count: 0,
                state: TaskNodeState::Succeeded {
                    worker_conv_id: format!("worker-{i:02}"),
                    landed_sha: None,
                    completed_at_ms: 1_000 + i as i64,
                    note: None,
                },
            };
            store.docs.lock().unwrap().insert(
                format!(
                    "{}{}",
                    document_key_prefix(owner, project, "task_nodes"),
                    id
                ),
                (i as i64 + 1, serde_json::to_value(&node).unwrap()),
            );
            expected_nodes.insert(id, node);
        }

        let mut expected_decisions = BTreeMap::new();
        for i in 0..5 {
            let id = format!("dec:{i:032x}");
            let dec = StoredRedlineDecision {
                decision_id: id.clone(),
                owner_id: owner,
                project_path: project.to_owned(),
                coordinator_conv_id: "coord-1".to_owned(),
                task_node_id: format!("node-{i:02}"),
                category: RedlineCategory::PublicReleaseOrPush,
                redline_evidence: "Publish release artifacts to registry".to_owned(),
                question_title: format!("Approve release {i}?"),
                options: vec![DecisionOption {
                    option_id: "approve".to_owned(),
                    label: "Approve".to_owned(),
                    impact_summary: "Proceed".to_owned(),
                }],
                timeout_fallback: TimeoutFallbackAction::SkipAsSafeNoop {
                    fallback_note: "skip".to_owned(),
                },
                expected_dag_revision: 3,
                context_sha256: "abc".to_owned(),
                created_at_ms: 2_000 + i as i64,
                state: DecisionLifecycleState::PendingOwner {
                    expires_at_ms: 9_000_000,
                    presenter_surface: PresenterSurface::StudioUnifiedInbox,
                },
            };
            store.docs.lock().unwrap().insert(
                format!("{}{}", document_key_prefix(owner, project, "decisions"), id),
                (2, serde_json::to_value(&dec).unwrap()),
            );
            expected_decisions.insert(id, dec);
        }

        let mut expected_memos = BTreeMap::new();
        for i in 0..5 {
            let id = format!("memo:{i:024x}");
            let memo = OptimisticDecisionMemo {
                memo_id: id.clone(),
                owner_id: owner,
                project_path: project.to_owned(),
                dag_revision: 3,
                task_node_id: format!("node-{i:02}"),
                title: format!("Default choice {i}"),
                applied_default_option: "opt-a".to_owned(),
                alternative_options: Vec::new(),
                rework_objective_template: "Rework".to_owned(),
                created_at_ms: 3_000 + i as i64,
                status: MemoStatus::ActiveDefaultApplied,
            };
            store.docs.lock().unwrap().insert(
                format!(
                    "{}{}",
                    document_key_prefix(owner, project, "decision_memos"),
                    id
                ),
                (3, serde_json::to_value(&memo).unwrap()),
            );
            expected_memos.insert(id, memo);
        }

        let mut expected_directives = BTreeMap::new();
        for i in 0..5 {
            let id = format!("dir:{i:032x}");
            let dir = ScopedDirective {
                directive_id: id.clone(),
                owner_id: owner,
                source_router_conv_id: "router-1".to_owned(),
                source_turn_id: format!("turn-{i}"),
                target_project_path: project.to_owned(),
                clean_objective: format!("Directive {i}"),
                constraints: Vec::new(),
                origin_kind: DirectiveOriginKind::DirectProjectChat,
                created_at_ms: 4_000 + i as i64,
                revoked_at_ms: None,
                revoke_reason: None,
            };
            store.docs.lock().unwrap().insert(
                format!(
                    "{}{}",
                    document_key_prefix(owner, project, "scoped_directives"),
                    id
                ),
                (4, serde_json::to_value(&dir).unwrap()),
            );
            expected_directives.insert(id, dir);
        }

        store.heads.lock().unwrap().insert(
            (owner, project.to_owned()),
            (
                9,
                json!({
                    "owner": owner,
                    "projectPath": project,
                    "state": {
                        DAG_STATE_KEY: {
                            "dagRevision": 3,
                            "maxParallelSlots": 4,
                            "nodeIds": node_ids,
                        }
                    }
                }),
            ),
        );

        let routes = NativeRoutes::with_store(store.clone());

        // Case A: active_node_ids populated -> 1 head get + 1 query_many(get) + 1 query_many(list) = 3 RPCs!
        store.reset_counts();
        let snap = load_snapshot(&routes, owner, project).await.unwrap();
        let rpcs_with_node_ids = store.rpc_calls.load(Ordering::SeqCst);
        assert!(
            rpcs_with_node_ids <= 6,
            "expected <= 6 RPCs for 35-doc snapshot, got {rpcs_with_node_ids}"
        );
        assert_eq!(rpcs_with_node_ids, 3);
        assert_eq!(snap.head_revision, 9);
        assert_eq!(snap.dag_revision, 3);
        assert_eq!(snap.nodes, expected_nodes);
        assert_eq!(snap.decisions, expected_decisions);
        assert_eq!(snap.memos, expected_memos);
        assert_eq!(snap.directives, expected_directives);
        assert_eq!(snap.node_versions.get("node-19"), Some(&20));
        assert_eq!(snap.decision_versions.len(), 5);
        assert_eq!(snap.memo_versions.len(), 5);
        assert_eq!(snap.directive_versions.len(), 5);

        // Case B: empty active_node_ids -> 1 head get + 1 query_many(list include_value=true) = 2 RPCs!
        store.heads.lock().unwrap().insert(
            (owner, project.to_owned()),
            (
                10,
                json!({
                    "owner": owner,
                    "projectPath": project,
                    "state": {
                        DAG_STATE_KEY: {
                            "dagRevision": 3,
                            "maxParallelSlots": 4,
                            "nodeIds": [],
                        }
                    }
                }),
            ),
        );
        store.reset_counts();
        let snap_full_scan = load_snapshot(&routes, owner, project).await.unwrap();
        let rpcs_full_scan = store.rpc_calls.load(Ordering::SeqCst);
        assert_eq!(rpcs_full_scan, 2);
        assert_eq!(snap_full_scan.nodes, expected_nodes);
        assert_eq!(snap_full_scan.decisions, expected_decisions);
        assert_eq!(snap_full_scan.memos, expected_memos);
        assert_eq!(snap_full_scan.directives, expected_directives);

        // Case C: legacy server/mock that omits `value` in list -> falls back cleanly via batched query_many.
        store.honor_include_value.store(false, Ordering::SeqCst);
        store.reset_counts();
        let snap_fallback = load_snapshot(&routes, owner, project).await.unwrap();
        assert_eq!(snap_fallback.nodes, expected_nodes);
        assert_eq!(snap_fallback.decisions, expected_decisions);
        assert_eq!(snap_fallback.memos, expected_memos);
        assert_eq!(snap_fallback.directives, expected_directives);
        // 1 head + 1 query_many(list) + 4 fallback query_many(get) = 6 RPCs (zero N+1!)
        assert_eq!(store.rpc_calls.load(Ordering::SeqCst), 6);

        // Case D: pagination > PAGE_ROWS (70 directives) with include_value=true.
        store.honor_include_value.store(true, Ordering::SeqCst);
        for i in 5..70 {
            let id = format!("dir:{i:032x}");
            let dir = ScopedDirective {
                directive_id: id.clone(),
                owner_id: owner,
                source_router_conv_id: "router-1".to_owned(),
                source_turn_id: format!("turn-{i}"),
                target_project_path: project.to_owned(),
                clean_objective: format!("Directive {i}"),
                constraints: Vec::new(),
                origin_kind: DirectiveOriginKind::DirectProjectChat,
                created_at_ms: 4_000 + i as i64,
                revoked_at_ms: None,
                revoke_reason: None,
            };
            store.docs.lock().unwrap().insert(
                format!(
                    "{}{}",
                    document_key_prefix(owner, project, "scoped_directives"),
                    id
                ),
                (4, serde_json::to_value(&dir).unwrap()),
            );
            expected_directives.insert(id, dir);
        }
        store.reset_counts();
        let snap_paginated = load_snapshot(&routes, owner, project).await.unwrap();
        assert_eq!(snap_paginated.directives, expected_directives);
        // 1 head + 1 query_many(list first pages) + 1 follow-up list page for directives = 3 RPCs!
        assert_eq!(store.rpc_calls.load(Ordering::SeqCst), 3);
    }

    /// Strict optimistic-CAS in-memory project dispatch store used to benchmark
    /// and verify contention-free coalesced commits and multi-owner sweeps.
    struct CasBenchStore {
        heads: StdMutex<HashMap<(i64, String), (i64, Value)>>,
        docs: StdMutex<BTreeMap<String, (i64, Value)>>,
        commit_attempts: std::sync::atomic::AtomicUsize,
        commit_successes: std::sync::atomic::AtomicUsize,
        cas_conflicts: std::sync::atomic::AtomicUsize,
        head_reads: std::sync::atomic::AtomicUsize,
        external_head_bumps_remaining: std::sync::atomic::AtomicUsize,
        simulate_read_delay_us: u64,
    }

    impl CasBenchStore {
        fn new(simulate_read_delay_us: u64) -> Self {
            Self {
                heads: StdMutex::new(HashMap::new()),
                docs: StdMutex::new(BTreeMap::new()),
                commit_attempts: std::sync::atomic::AtomicUsize::new(0),
                commit_successes: std::sync::atomic::AtomicUsize::new(0),
                cas_conflicts: std::sync::atomic::AtomicUsize::new(0),
                head_reads: std::sync::atomic::AtomicUsize::new(0),
                external_head_bumps_remaining: std::sync::atomic::AtomicUsize::new(0),
                simulate_read_delay_us,
            }
        }

        fn seed_running_nodes(&self, owner: i64, project: &str, count: usize) {
            let mut node_ids = Vec::with_capacity(count);
            for i in 0..count {
                let id = format!("node-{i:02}");
                node_ids.push(id.clone());
                let mut n = node(&id, 0);
                n.state = TaskNodeState::Running {
                    worker_conv_id: format!("worker-{owner}-{i:02}"),
                    attempt_id: format!("att-{i:02}"),
                    isolation: WriteIsolationMode::ReadOnly,
                    started_at_ms: 1_000,
                    lease_expires_at_ms: 180_000,
                    step_count: 0,
                    last_tool_name: None,
                    touched_files_count: 0,
                    last_progress_at_ms: 1_000,
                    progress_units: 0,
                };
                self.docs.lock().unwrap().insert(
                    format!(
                        "{}{}",
                        document_key_prefix(owner, project, "task_nodes"),
                        id
                    ),
                    (1, serde_json::to_value(&n).unwrap()),
                );
            }
            self.heads.lock().unwrap().insert(
                (owner, project.to_owned()),
                (
                    1,
                    json!({
                        "owner": owner,
                        "projectPath": project,
                        "state": {
                            DAG_STATE_KEY: {
                                "dagRevision": 1,
                                "maxParallelSlots": count,
                                "nodeIds": node_ids,
                                "updatedAtMs": 1_000,
                                "needsSweep": true,
                            }
                        }
                    }),
                ),
            );
        }
    }

    impl crate::routes::ApiStoragePort for CasBenchStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            use std::sync::atomic::Ordering;
            let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
            let project = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            match operation {
                "project.dispatch.get" => {
                    let collection = payload
                        .get("collection")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                    if collection == HEAD_COLLECTION && id == HEADS_ROOT_ID {
                        self.head_reads.fetch_add(1, Ordering::SeqCst);
                        if self.simulate_read_delay_us > 0 {
                            std::thread::sleep(Duration::from_micros(self.simulate_read_delay_us));
                        }
                        let heads = self.heads.lock().unwrap();
                        return Ok(match heads.get(&(owner, project.to_owned())) {
                            Some((ver, val)) => {
                                json!({"value": val, "version": ver, "updated_at_ms": 0})
                            }
                            None => Value::Null,
                        });
                    }
                    let key = format!("{}{}", document_key_prefix(owner, project, collection), id);
                    let docs = self.docs.lock().unwrap();
                    Ok(match docs.get(&key) {
                        Some((ver, val)) => {
                            json!({"value": val, "version": ver, "updated_at_ms": 0})
                        }
                        None => Value::Null,
                    })
                }
                "project.dispatch.list" => {
                    let collection = payload
                        .get("collection")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = document_key_prefix(owner, project, collection);
                    let after = payload
                        .get("after_key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(64) as usize;
                    let docs = self.docs.lock().unwrap();
                    let rows: Vec<Value> = docs
                        .iter()
                        .filter(|(k, _)| k.starts_with(&prefix) && k.as_str() > after)
                        .take(limit)
                        .map(|(k, (ver, val))| {
                            json!({"key": k, "version": ver, "value": val, "updated_at_ms": 0})
                        })
                        .collect();
                    Ok(Value::Array(rows))
                }
                "project.dispatch.projects" => {
                    let heads = self.heads.lock().unwrap();
                    let rows: Vec<Value> = heads
                        .iter()
                        .filter(|((row_owner, _), _)| *row_owner == owner)
                        .map(|((_, proj), (ver, val))| {
                            json!({
                                "key": format!("{owner}:{proj}:head:root"),
                                "value": val,
                                "version": ver,
                                "updated_at_ms": 0
                            })
                        })
                        .collect();
                    Ok(Value::Array(rows))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            use std::sync::atomic::Ordering;
            if operation != "project.dispatch.commit" {
                return Ok(json!({}));
            }
            self.commit_attempts.fetch_add(1, Ordering::SeqCst);
            let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
            let project = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let expected = payload
                .get("expected_revision")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let head_state = payload.get("head").cloned().unwrap_or(Value::Null);
            let changes = payload
                .get("changes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut heads = self.heads.lock().unwrap();
            let mut docs = self.docs.lock().unwrap();

            // Optional fault injection: simulate an external replica advancing
            // the head concurrently right before our commit arrives.
            if self
                .external_head_bumps_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                    if v > 0 {
                        Some(v - 1)
                    } else {
                        None
                    }
                })
                .is_ok()
            {
                if let Some((ver, _)) = heads.get_mut(&(owner, project.to_owned())) {
                    *ver += 1;
                }
            }

            let current = heads
                .get(&(owner, project.to_owned()))
                .map(|(v, _)| *v)
                .unwrap_or(0);
            if current != expected {
                self.cas_conflicts.fetch_add(1, Ordering::SeqCst);
                return Err(RouteStorageError::new(
                    "database_conflict",
                    format!("head version conflict: expected {expected}, actual {current}"),
                    false,
                    None,
                    None,
                ));
            }

            let mut staged = Vec::with_capacity(changes.len());
            for change in &changes {
                let col = change["collection"].as_str().unwrap_or("");
                let id = change["id"].as_str().unwrap_or("");
                let exp_ver = change["expected_version"].as_i64().unwrap_or(-1);
                let val = change["value"].clone();
                let key = format!("{}{}", document_key_prefix(owner, project, col), id);
                let cur_ver = docs.get(&key).map(|(v, _)| *v).unwrap_or(0);
                if cur_ver != exp_ver {
                    self.cas_conflicts.fetch_add(1, Ordering::SeqCst);
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        format!("doc conflict on {col}/{id}"),
                        false,
                        None,
                        None,
                    ));
                }
                staged.push((key, cur_ver + 1, val));
            }

            for (key, next_ver, val) in staged {
                docs.insert(key, (next_ver, val));
            }
            let next_head = current + 1;
            heads.insert(
                (owner, project.to_owned()),
                (
                    next_head,
                    json!({
                        "owner": owner,
                        "projectPath": project,
                        "state": head_state,
                    }),
                ),
            );
            self.commit_successes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"version": next_head}))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_32_way_dag_updates_coalesce_with_zero_cas_conflicts_and_zero_starvation() {
        use std::sync::atomic::Ordering;

        const WORKERS: usize = 32;
        const OWNER: i64 = 7;
        const PROJECT: &str = "/workspace/proj-32way-bench";

        // 1. Baseline: simulate the legacy uncoordinated 8-retry blind CAS loop
        //    against the exact same 32-way concurrent arrival burst.
        let legacy_store = Arc::new(CasBenchStore::new(500));
        legacy_store.seed_running_nodes(OWNER, PROJECT, WORKERS);
        let legacy_routes = NativeRoutes::with_store(
            Arc::clone(&legacy_store) as Arc<dyn crate::routes::ApiStoragePort>
        );
        let barrier = Arc::new(tokio::sync::Barrier::new(WORKERS));
        let mut legacy_jobs = tokio::task::JoinSet::new();
        for i in 0..WORKERS {
            let routes = Arc::clone(&legacy_routes);
            let barrier = Arc::clone(&barrier);
            legacy_jobs.spawn(async move {
                barrier.wait().await;
                let node_id = format!("node-{i:02}");
                for attempt in 1..=MAX_HEAD_CAS_RETRIES {
                    let snap = load_snapshot(&routes, OWNER, PROJECT).await.unwrap();
                    let mut next = snap.clone();
                    if let Some(n) = next.nodes.get_mut(&node_id) {
                        n.state = TaskNodeState::Succeeded {
                            worker_conv_id: format!("worker-{OWNER}-{i:02}"),
                            completed_at_ms: 2_000,
                            landed_sha: Some(format!("sha-{i:02}")),
                            note: None,
                        };
                    }
                    let changes = collect_changes(
                        "task_nodes",
                        &snap.nodes,
                        &next.nodes,
                        &snap.node_versions,
                    )
                    .unwrap();
                    let mut payload = owner_payload(OWNER, PROJECT);
                    payload.insert("expected_revision".into(), Value::from(snap.head_revision));
                    payload.insert("head".into(), json!(next.head_state));
                    payload.insert("changes".into(), Value::Array(changes));
                    match routes
                        .command("project.dispatch.commit", payload, None)
                        .await
                    {
                        Ok(_) => return true,
                        Err(err)
                            if err.code == "database_conflict"
                                && attempt < MAX_HEAD_CAS_RETRIES =>
                        {
                            tokio::time::sleep(Duration::from_millis(3 * attempt as u64)).await;
                        }
                        Err(_) => return false,
                    }
                }
                false
            });
        }
        let mut legacy_ok = 0usize;
        while let Some(res) = legacy_jobs.join_next().await {
            if res.unwrap() {
                legacy_ok += 1;
            }
        }
        let legacy_conflicts = legacy_store.cas_conflicts.load(Ordering::SeqCst);
        let legacy_commits = legacy_store.commit_successes.load(Ordering::SeqCst);

        // 2. Coalesced coordinator: 32 concurrent async tasks updating distinct
        //    DAG nodes on the same project simultaneously via `commit_dag_transition_with_cas`.
        let coalesced_store = Arc::new(CasBenchStore::new(500));
        coalesced_store.seed_running_nodes(OWNER, PROJECT, WORKERS);
        let routes = NativeRoutes::with_store(
            Arc::clone(&coalesced_store) as Arc<dyn crate::routes::ApiStoragePort>
        );
        let barrier = Arc::new(tokio::sync::Barrier::new(WORKERS));
        let start = std::time::Instant::now();
        let mut jobs = tokio::task::JoinSet::new();
        for i in 0..WORKERS {
            let routes = Arc::clone(&routes);
            let barrier = Arc::clone(&barrier);
            jobs.spawn(async move {
                barrier.wait().await;
                let node_id = format!("node-{i:02}");
                commit_dag_transition_with_cas(
                    &routes,
                    OWNER,
                    PROJECT,
                    |snapshot| {
                        let node = snapshot
                            .nodes
                            .get_mut(&node_id)
                            .ok_or_else(|| DispatchError::NotFound(format!("missing {node_id}")))?;
                        node.state = TaskNodeState::Succeeded {
                            worker_conv_id: format!("worker-{OWNER}-{i:02}"),
                            completed_at_ms: 2_000,
                            landed_sha: Some(format!("sha-{i:02}")),
                            note: None,
                        };
                        Ok(i)
                    },
                    None,
                )
                .await
            });
        }
        let mut succeeded = 0usize;
        while let Some(res) = jobs.join_next().await {
            assert!(
                res.unwrap().is_ok(),
                "every concurrent DAG update must succeed with zero CAS starvation"
            );
            succeeded += 1;
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let coalesced_conflicts = coalesced_store.cas_conflicts.load(Ordering::SeqCst);
        let coalesced_commits = coalesced_store.commit_successes.load(Ordering::SeqCst);
        let coalesced_attempts = coalesced_store.commit_attempts.load(Ordering::SeqCst);

        eprintln!(
            "[BENCH] 32-way DAG dispatch contention: BEFORE(legacy blind CAS) ok={legacy_ok}/{WORKERS} conflicts={legacy_conflicts} commits={legacy_commits} | AFTER(coalesced coordinator) ok={succeeded}/{WORKERS} conflicts={coalesced_conflicts} commits={coalesced_commits} attempts={coalesced_attempts} elapsed={elapsed_ms:.2}ms"
        );

        assert_eq!(
            succeeded, WORKERS,
            "100% (32/32) concurrent updates must succeed"
        );
        assert_eq!(coalesced_conflicts, 0, "zero in-process CAS conflicts");
        assert_eq!(coalesced_attempts, coalesced_commits);
        assert!(
            coalesced_commits < WORKERS,
            "expected coalesced head commits (< {WORKERS}), got {coalesced_commits}"
        );

        // Verify ALL 32 distinct node transitions persisted with zero lost updates.
        let final_snap = load_snapshot(&routes, OWNER, PROJECT).await.unwrap();
        assert_eq!(final_snap.nodes.len(), WORKERS);
        for i in 0..WORKERS {
            let id = format!("node-{i:02}");
            assert!(
                matches!(
                    final_snap.nodes[&id].state,
                    TaskNodeState::Succeeded { ref landed_sha, .. } if landed_sha.as_deref() == Some(&format!("sha-{i:02}"))
                ),
                "node {id} lost its committed state: {:?}",
                final_snap.nodes[&id].state
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn coalesced_batch_isolates_per_caller_business_errors_from_siblings() {
        use std::sync::atomic::Ordering;

        let store = Arc::new(CasBenchStore::new(500));
        store.seed_running_nodes(7, "/workspace/proj-err-iso", 8);
        let routes =
            NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>);
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut jobs = tokio::task::JoinSet::new();
        for i in 0..8usize {
            let routes = Arc::clone(&routes);
            let barrier = Arc::clone(&barrier);
            jobs.spawn(async move {
                barrier.wait().await;
                let node_id = format!("node-{i:02}");
                let result = commit_dag_transition_with_cas(
                    &routes,
                    7,
                    "/workspace/proj-err-iso",
                    |snapshot| {
                        if i == 0 || i == 3 {
                            // Even if a failing caller mutates candidate before
                            // returning Err, its mutation must be rolled back.
                            snapshot.nodes.clear();
                            return Err(DispatchError::Invalid(format!("rejected-{i}")));
                        }
                        let n = snapshot.nodes.get_mut(&node_id).unwrap();
                        n.state = TaskNodeState::Succeeded {
                            worker_conv_id: format!("worker-7-{i:02}"),
                            completed_at_ms: 3_000,
                            landed_sha: Some(format!("ok-{i:02}")),
                            note: None,
                        };
                        Ok(i)
                    },
                    None,
                )
                .await;
                (i, result.is_ok())
            });
        }
        let mut ok_count = 0usize;
        let mut err_count = 0usize;
        while let Some(res) = jobs.join_next().await {
            let (idx, is_ok) = res.unwrap();
            if idx == 0 || idx == 3 {
                assert!(
                    !is_ok,
                    "caller {idx} should fail with its own business error"
                );
                err_count += 1;
            } else {
                assert!(is_ok, "sibling caller {idx} must commit cleanly");
                ok_count += 1;
            }
        }
        assert_eq!(ok_count, 6);
        assert_eq!(err_count, 2);
        assert_eq!(store.cas_conflicts.load(Ordering::SeqCst), 0);
        let final_snap = load_snapshot(&routes, 7, "/workspace/proj-err-iso")
            .await
            .unwrap();
        assert_eq!(final_snap.nodes.len(), 8);
        assert!(matches!(
            final_snap.nodes["node-00"].state,
            TaskNodeState::Running { .. }
        ));
        assert!(matches!(
            final_snap.nodes["node-01"].state,
            TaskNodeState::Succeeded { .. }
        ));
    }

    #[tokio::test]
    async fn cross_process_head_progress_converges_beyond_max_head_cas_retries() {
        use std::sync::atomic::Ordering;

        let store = Arc::new(CasBenchStore::new(0));
        store.seed_running_nodes(7, "/workspace/proj-xproc", 1);
        // Inject 12 genuine cross-process head advances (> MAX_HEAD_CAS_RETRIES = 8).
        store
            .external_head_bumps_remaining
            .store(MAX_HEAD_CAS_RETRIES + 4, Ordering::SeqCst);
        let routes =
            NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>);

        let (_, _) = commit_dag_transition_with_cas(
            &routes,
            7,
            "/workspace/proj-xproc",
            |snapshot| {
                snapshot.nodes.get_mut("node-00").unwrap().state = TaskNodeState::Succeeded {
                    worker_conv_id: "worker-7-00".into(),
                    completed_at_ms: 4_000,
                    landed_sha: Some("xproc-sha".into()),
                    note: None,
                };
                Ok(())
            },
            None,
        )
        .await
        .expect("genuine cross-process progress must converge without retry-cap starvation");

        assert_eq!(
            store.cas_conflicts.load(Ordering::SeqCst),
            MAX_HEAD_CAS_RETRIES + 4
        );
        assert_eq!(store.commit_successes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sweep_active_projects_for_owners_isolates_multiple_owners() {
        struct NoopPort;
        impl DispatchEffectPort for NoopPort {
            fn abort_worker(
                &self,
                _owner_user_id: i64,
                _project_path: &str,
                _command: &AbortWorkerCommand,
            ) -> Result<(), String> {
                Ok(())
            }
            fn spawn_worker(
                &self,
                _owner_user_id: i64,
                _project_path: &str,
                _command: &SpawnWorkerCommand,
            ) -> Result<(), String> {
                Ok(())
            }
        }

        let store = Arc::new(CasBenchStore::new(0));
        store.seed_running_nodes(7, "/workspace/owner-7", 1);
        store.seed_running_nodes(9, "/workspace/owner-9", 1);
        let routes =
            NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>);
        let port: Arc<dyn DispatchEffectPort> = Arc::new(NoopPort);

        let outcomes = sweep_active_projects_for_owners(&routes, &[7, 9], Some(port), 5_000).await;
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].0, 7);
        assert!(outcomes[0].1.is_ok());
        assert_eq!(outcomes[1].0, 9);
        assert!(outcomes[1].1.is_ok());
    }

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn scheduled_task_command_id_is_content_addressed_and_bounded() {
        let now_iso = "2026-12-17T10:05:00";
        let mut p1 = Map::new();
        p1.insert("namespace".into(), json!("router.proactive.held.v1"));
        p1.insert("key".into(), json!("7:held-1"));
        p1.insert("user_id".into(), json!(7));
        p1.insert(
            "value".into(),
            json!({
                "released": true,
                "releasedAt": now_iso,
                "meta": {"b": 2, "a": [{"d": 4, "c": 3}]},
            }),
        );

        let mut p2 = Map::new();
        p2.insert(
            "value".into(),
            json!({
                "meta": {"a": [{"c": 3, "d": 4}], "b": 2},
                "releasedAt": now_iso,
                "released": true,
            }),
        );
        p2.insert("user_id".into(), json!(7));
        p2.insert("key".into(), json!("7:held-1"));
        p2.insert("namespace".into(), json!("router.proactive.held.v1"));

        for (op, kind, scope) in [
            ("record.put", "proactive.digest", "7"),
            ("record.put", "proactive.quiet-release.mark", "7:held-1"),
            ("record.put", "proactive.quiet-release", "7"),
            ("record.put", "provider.probe.daily", "7"),
            ("record.put", "daily.optimizer", "7"),
            (
                "scheduler.task.update",
                "scheduler.disable-invalid-once",
                "task-1",
            ),
            ("scheduler.task.record_result", "scheduler.result", "task-1"),
            ("scheduler.task.update", "scheduler.exec-meta", "task-1"),
        ] {
            let (ret1, id1) = scheduled_task_command_id(op, 7, kind, scope, now_iso, p1.clone());
            let (_, id2) = scheduled_task_command_id(op, 7, kind, scope, now_iso, p2.clone());
            assert_eq!(ret1, p1);
            assert_eq!(
                id1, id2,
                "{kind}: key insertion order must not change cmd_id"
            );
            let expected_prefix = format!("{kind}:{scope}:{now_iso}:");
            let suffix = id1
                .strip_prefix(&expected_prefix)
                .unwrap_or_else(|| panic!("{kind}: expected prefix {expected_prefix}, got {id1}"));
            assert!(
                is_lower_hex_of_len(suffix, 16),
                "{kind}: expected 16-hex suffix, got {suffix}"
            );

            let mut p_changed = p1.clone();
            p_changed.insert(
                "value".into(),
                json!({"released": true, "releasedAt": now_iso, "summary": "updated"}),
            );
            let (_, id_changed) = scheduled_task_command_id(op, 7, kind, scope, now_iso, p_changed);
            assert_ne!(
                id1, id_changed,
                "{kind}: same-second distinct payload must differ"
            );

            let mut p_meta = p1.clone();
            p_meta.insert("expected_version".into(), json!(2));
            let (_, id_meta) = scheduled_task_command_id(op, 7, kind, scope, now_iso, p_meta);
            assert_ne!(
                id1, id_meta,
                "{kind}: differing expected_version must differ"
            );

            let (_, id_owner) = scheduled_task_command_id(op, 8, kind, scope, now_iso, p1.clone());
            assert_ne!(id1, id_owner, "{kind}: differing owner_user_id must differ");

            let (_, id_other_op) =
                scheduled_task_command_id("other.op", 7, kind, scope, now_iso, p1.clone());
            assert_ne!(id1, id_other_op, "{kind}: differing operation must differ");

            let (_, id_other_ts) =
                scheduled_task_command_id(op, 7, kind, scope, "2026-12-17T10:05:01", p1.clone());
            assert_ne!(id1, id_other_ts, "{kind}: differing timestamp must differ");

            for bad_scope in [
                "k".repeat(250),
                "记".repeat(100),
                "bad\0key".to_owned(),
                "bad\nkey".to_owned(),
            ] {
                let (_, fb1) =
                    scheduled_task_command_id(op, 7, kind, &bad_scope, now_iso, p1.clone());
                let (_, fb2) =
                    scheduled_task_command_id(op, 7, kind, &bad_scope, now_iso, p1.clone());
                let mut p_diff = p1.clone();
                p_diff.insert("tenant_id".into(), json!(3));
                let (_, fb_diff) =
                    scheduled_task_command_id(op, 7, kind, &bad_scope, now_iso, p_diff);
                let (_, fb_owner) =
                    scheduled_task_command_id(op, 8, kind, &bad_scope, now_iso, p1.clone());
                assert_eq!(fb1, fb2);
                assert_ne!(fb1, fb_diff);
                assert_ne!(fb1, fb_owner);
                assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
                assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
                assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
                let fb_suffix = fb1
                    .strip_prefix(&format!("{kind}:7:"))
                    .unwrap_or_else(|| panic!("{kind}: bad fallback {fb1}"));
                assert!(is_lower_hex_of_len(fb_suffix, 64));
            }

            let (_, fb_ts) =
                scheduled_task_command_id(op, i64::MIN, kind, scope, &"t".repeat(250), p1.clone());
            assert!(fb_ts.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb_ts.bytes().any(|b| b.is_ascii_control()));
            let (_, fb_ts_nul) =
                scheduled_task_command_id(op, 7, kind, scope, "2026-12-17\0T10:05:00", p1.clone());
            assert!(fb_ts_nul.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb_ts_nul.bytes().any(|b| b.is_ascii_control()));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_bounded_scheduler_shell_bounds_output_scrubs_env_and_preserves_contract() {
        struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                for (k, prev) in self.0.drain(..).rev() {
                    match prev {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }

        let vars = [
            ("TOFU_W25_SCHED_TEST_SECRET", "s1"),
            ("TOFU_W25_SCHED_TEST_TOKEN", "s2"),
            ("TOFU_W25_SCHED_TEST_PASSWORD", "s3"),
            ("TOFU_W25_SCHED_TEST_API_KEY", "s4"),
            ("TOFU_W25_SCHED_TEST_PRIVATE_KEY", "s5"),
            ("TOFU_STORAGE_W25_SCHED_TEST", "s6"),
            ("TOFU_W25_SCHED_TEST_PUBLIC", "visible"),
        ];
        let _guard = EnvGuard(
            vars.iter()
                .map(|&(k, v)| {
                    let prev = std::env::var_os(k);
                    std::env::set_var(k, v);
                    (k, prev)
                })
                .collect(),
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let canon_cwd = std::fs::canonicalize(tmp.path()).expect("canonical cwd");

        // Normal stdout, empty stdout, combined stdout/stderr, stdin=/dev/null, cwd, exit codes.
        assert_eq!(
            run_bounded_scheduler_shell("printf ' hello world \\n'", tmp.path(), 5).await,
            (true, "hello world".to_owned())
        );
        assert_eq!(
            run_bounded_scheduler_shell("cat", tmp.path(), 5).await,
            (true, "exit 0".to_owned())
        );
        assert_eq!(
            run_bounded_scheduler_shell("printf 'out\\n'; printf 'err\\n' >&2", tmp.path(), 5)
                .await,
            (true, "out\nerr".to_owned())
        );
        assert_eq!(
            run_bounded_scheduler_shell("printf 'boom\\n' >&2; exit 7", tmp.path(), 5).await,
            (false, "exit 7: boom".to_owned())
        );
        assert_eq!(
            run_bounded_scheduler_shell("exit 3", tmp.path(), 5).await,
            (false, "exit 3".to_owned())
        );
        assert_eq!(
            run_bounded_scheduler_shell("pwd -P", tmp.path(), 5).await,
            (true, canon_cwd.display().to_string())
        );

        // Sensitive env vars are scrubbed while non-sensitive ones pass through.
        let (ok, env_out) = run_bounded_scheduler_shell(
            "printf '%s|%s|%s|%s|%s|%s|%s' \"$TOFU_W25_SCHED_TEST_SECRET\" \"$TOFU_W25_SCHED_TEST_TOKEN\" \"$TOFU_W25_SCHED_TEST_PASSWORD\" \"$TOFU_W25_SCHED_TEST_API_KEY\" \"$TOFU_W25_SCHED_TEST_PRIVATE_KEY\" \"$TOFU_STORAGE_W25_SCHED_TEST\" \"$TOFU_W25_SCHED_TEST_PUBLIC\"",
            tmp.path(),
            5,
        )
        .await;
        assert!(ok);
        assert_eq!(env_out, "||||||visible");

        // Runaway stdout (> MAX_NATIVE_JSON_BODY_BYTES) is drained and truncated to 4000 chars.
        let pad_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES + 262_144;
        let (ok, big_out) = run_bounded_scheduler_shell(
            &format!("head -c {pad_bytes} /dev/zero | tr '\\0' 'x'"),
            tmp.path(),
            10,
        )
        .await;
        assert!(ok);
        assert_eq!(big_out, "x".repeat(4000));

        // Bytes past MAX_NATIVE_JSON_BODY_BYTES are never buffered prior to trim/truncation.
        let (ok, ws_out) = run_bounded_scheduler_shell(
            &format!("head -c {pad_bytes} /dev/zero | tr '\\0' ' '; printf 'AFTER_CAP'"),
            tmp.path(),
            10,
        )
        .await;
        assert!(ok);
        assert_eq!(
            ws_out, "exit 0",
            "expected stdout past MAX_NATIVE_JSON_BODY_BYTES to be discarded before trim"
        );

        // Concurrent runaway stderr alongside normal stdout does not deadlock.
        let (ok, mixed_out) = run_bounded_scheduler_shell(
            &format!("head -c {pad_bytes} /dev/zero | tr '\\0' 'e' >&2; printf 'ok\\n'"),
            tmp.path(),
            10,
        )
        .await;
        assert!(ok);
        assert!(mixed_out.starts_with("ok\n"));
        assert_eq!(mixed_out.chars().count(), 4000);

        // Spawn error (missing cwd) retains the `spawn failed:` prefix.
        let missing_cwd = tmp.path().join("no-such-dir");
        let (ok, err_out) = run_bounded_scheduler_shell("echo hi", &missing_cwd, 5).await;
        assert!(!ok);
        assert!(
            err_out.starts_with("spawn failed: "),
            "unexpected spawn error: {err_out}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_bounded_scheduler_shell_times_out_and_kills_process_group() {
        fn pid_is_alive(pid: u32) -> bool {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let pid_file = tmp.path().join("grandchild.pid");
        let cmd = format!(
            "sleep 15 & echo $! > \"{pid}.tmp\" && mv \"{pid}.tmp\" \"{pid}\"; wait",
            pid = pid_file.display()
        );
        let started = tokio::time::Instant::now();
        // timeout_secs=1 clamps to 5s while preserving the caller-visible format string.
        let (ok, msg) = run_bounded_scheduler_shell(&cmd, tmp.path(), 1).await;
        let elapsed = started.elapsed();
        assert!(!ok);
        assert_eq!(msg, "timed out after 1s");
        assert!(
            elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(10),
            "expected clamped 5s timeout, got {elapsed:?}"
        );
        let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while pid_is_alive(grandchild_pid) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let alive = pid_is_alive(grandchild_pid);
        if alive {
            let _ = std::process::Command::new("kill")
                .args(["-9", &grandchild_pid.to_string()])
                .status();
        }
        assert!(
            !alive,
            "scheduler shell timeout left grandchild pid {grandchild_pid} alive"
        );
    }

    fn read_dispatch_lead_audit_records(logs_dir: &std::path::Path) -> Vec<Value> {
        let dir = logs_dir.join("lead-audit");
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("lead-audit-") || !name.ends_with(".jsonl") {
                continue;
            }
            let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
            for line in text.lines() {
                if let Ok(value) = serde_json::from_str::<Value>(line) {
                    rows.push(value);
                }
            }
        }
        rows
    }

    fn attention_item(
        project_path: &str,
        conversation_id: &str,
        dangling_decision: usize,
        orphaned_dispatch: usize,
        ready_to_dispatch: usize,
        recheckable_external_wait: usize,
        board_revision: u64,
    ) -> ProjectBoardAttentionItem {
        ProjectBoardAttentionItem {
            project_path: project_path.to_owned(),
            conversation_id: conversation_id.to_owned(),
            dangling_decision,
            orphaned_dispatch,
            ready_to_dispatch,
            unverified_in_progress: 0,
            recheckable_external_wait,
            task_count: 1,
            task_key_count: 1,
            board_revision,
            goal_gap: None,
            code_goal_gap: None,
        }
    }

    #[test]
    fn watchdog_review_state_digest_is_deterministic_and_tracks_change() {
        let a = attention_item("/a", "coord-a", 0, 0, 0, 1, 1);
        let b = attention_item("/b", "coord-b", 0, 1, 0, 0, 3);
        let attention = BoardRevivalAttention {
            projects: vec![a, b],
        };
        let reordered_attention = BoardRevivalAttention {
            projects: attention.projects.iter().rev().cloned().collect(),
        };
        let signals = OpenWatchdogSignals {
            total: 2,
            newest_seen_ms: 2_000,
            entries: vec![("sig:z".into(), 2_000), ("sig:a".into(), 1_000)],
        };
        let reordered_signals = OpenWatchdogSignals {
            total: 2,
            newest_seen_ms: 2_000,
            entries: vec![("sig:a".into(), 1_000), ("sig:z".into(), 2_000)],
        };
        let digest = watchdog_review_state_digest(&attention, &signals);
        assert_eq!(digest.len(), 64);
        assert_eq!(
            digest,
            watchdog_review_state_digest(&reordered_attention, &reordered_signals),
            "digest must be order-independent over projects and signals"
        );
        let mut revised = attention.clone();
        revised.projects[0].board_revision = 2;
        assert_ne!(
            digest,
            watchdog_review_state_digest(&revised, &signals),
            "board revision change must move the fingerprint"
        );
        let mut recheckable_changed = attention.clone();
        recheckable_changed.projects[0].recheckable_external_wait = 2;
        assert_ne!(
            digest,
            watchdog_review_state_digest(&recheckable_changed, &signals),
            "recheckable wait count change must move the fingerprint"
        );
        let mut actionable_changed = attention.clone();
        actionable_changed.projects[1].ready_to_dispatch = 1;
        assert_ne!(
            digest,
            watchdog_review_state_digest(&actionable_changed, &signals),
            "actionable count change must move the fingerprint"
        );
        let seen_changed = OpenWatchdogSignals {
            total: 2,
            newest_seen_ms: 3_000,
            entries: vec![("sig:z".into(), 3_000), ("sig:a".into(), 1_000)],
        };
        assert_ne!(
            digest,
            watchdog_review_state_digest(&attention, &seen_changed),
            "signal occurrence timestamp change must move the fingerprint"
        );
        let extra_signal = OpenWatchdogSignals {
            total: 3,
            newest_seen_ms: 2_000,
            entries: vec![
                ("sig:a".into(), 1_000),
                ("sig:new".into(), 500),
                ("sig:z".into(), 2_000),
            ],
        };
        assert_ne!(
            digest,
            watchdog_review_state_digest(&attention, &extra_signal),
            "added pending signal must move the fingerprint"
        );
    }

    #[tokio::test]
    async fn watchdog_periodic_review_gates_unchanged_non_actionable_and_wakes_on_change() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        let router_home = crate::routes::resolve_realpath_lexical(
            &data_dir.join("router").join(owner.to_string()),
        );
        let watchdog_home =
            crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
        let router_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
        );
        let wd_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
        );
        let project = "/tmp/wd_fingerprint_recheckable";
        let project_binding_key =
            format!("{owner}:{}", crate::routes::sha256_hex(project.as_bytes()));
        let progress_key =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, project);
        let recheckable_board = |revision: u64| {
            json!({
                "taskKeys": ["k1"],
                "board": {
                    "revision": revision,
                    "updatedAt": 1_796_897_350_000i64,
                    "summary": "Idle external wait",
                    "tasks": [{
                        "title": "Wait for GPU slot",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "GPU 0",
                            "check": "nvidia-smi free > 40GB"
                        }
                    }]
                }
            })
        };
        {
            let mut recs = store.records.lock().unwrap();
            recs.insert(
                (
                    "project.coordination.binding.v1".into(),
                    format!("{owner}:{router_digest}"),
                ),
                (
                    1,
                    json!({
                        "conversationId": "coordinator-global",
                        "projectPath": router_home.to_string_lossy()
                    }),
                ),
            );
            recs.insert(
                (
                    "project.coordination.binding.v1".into(),
                    format!("{owner}:{wd_digest}"),
                ),
                (
                    1,
                    json!({
                        "conversationId": "coordinator-watchdog",
                        "projectPath": watchdog_home.to_string_lossy()
                    }),
                ),
            );
            recs.insert(
                (
                    "project.coordination.binding.v1".into(),
                    project_binding_key,
                ),
                (
                    1,
                    json!({
                        "user_id": owner,
                        "projectPath": project,
                        "conversationId": "coord-recheckable",
                        "availability": "available"
                    }),
                ),
            );
            recs.insert(
                (
                    "project.coordinator.progress.v1".into(),
                    progress_key.clone(),
                ),
                (1, recheckable_board(1)),
            );
        }
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "system-9-router-watchdog-review",
            "user_id": owner,
            "system_key": "router-watchdog-review",
            "name": "Watchdog review",
            "schedule": "* * * * *",
            "task_type": "router_watchdog_review",
            "command": "Periodic Router Watchdog review",
            "enabled": true
        })];
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let wd_wakes = || {
            port.wakes
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, conv, _)| conv == "coordinator-watchdog")
                .count()
        };
        let stored_fingerprint = || {
            store
                .records
                .lock()
                .unwrap()
                .get(&("watchdog.meta.v1".into(), format!("{owner}:review_state")))
                .and_then(|(_, value)| value["fingerprint"].as_str().map(str::to_owned))
        };

        // First sight of an idle recheckable board wakes Watchdog and stores its fingerprint.
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:11:00",
            1_796_897_460_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 1);
        let digest_v1 = stored_fingerprint().expect("stored fingerprint after wake");
        assert_eq!(digest_v1.len(), 64);
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let reviews: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .collect();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0]["stateDigest"], json!(digest_v1));
        assert_eq!(reviews[0]["boardRevision"], json!(1));
        let sched = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(sched["outcome"], json!("executed"));
        assert_eq!(sched["stateDigest"], json!(digest_v1));

        // Unchanged non-actionable (recheckable only) state: lightweight no-op, no wake, no board spam.
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:12:00",
            1_796_897_520_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 1);
        let records = read_dispatch_lead_audit_records(&logs_dir);
        assert_eq!(
            records
                .iter()
                .filter(|r| r["kind"] == "watchdog.review")
                .count(),
            1,
            "unchanged state must not repeat per-board watchdog.review records"
        );
        let sched = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(sched["outcome"], json!("skipped"));
        assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));
        assert_eq!(sched["stateDigest"], json!(digest_v1));
        assert_eq!(stored_fingerprint().as_deref(), Some(digest_v1.as_str()));

        // A real board change (revision bump) wakes immediately with a new digest.
        store.records.lock().unwrap().insert(
            (
                "project.coordinator.progress.v1".into(),
                progress_key.clone(),
            ),
            (2, recheckable_board(2)),
        );
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:13:00",
            1_796_897_580_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 2);
        let digest_v2 = stored_fingerprint().expect("stored fingerprint after revision change");
        assert_ne!(digest_v2, digest_v1);
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let reviews: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .collect();
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[1]["stateDigest"], json!(digest_v2));
        assert_eq!(reviews[1]["boardRevision"], json!(2));

        // Same state again: lightweight unchanged skip.
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:14:00",
            1_796_897_640_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 2);
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let sched = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));
        assert_eq!(sched["stateDigest"], json!(digest_v2));

        // A pending fault signal change alone wakes immediately.
        store.records.lock().unwrap().insert(
            ("watchdog.signals.v1".into(), "sig:gpu".into()),
            (
                1,
                json!({
                    "id": "sig:gpu",
                    "status": "open",
                    "last_seen_ms": 1_796_897_600_000u64
                }),
            ),
        );
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:15:00",
            1_796_897_700_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 3);
        let digest_v3 = stored_fingerprint().expect("stored fingerprint after signal change");
        assert_ne!(digest_v3, digest_v2);
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let reviews: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .collect();
        assert_eq!(reviews.len(), 3);
        assert_eq!(reviews[2]["openSignals"], json!(1));
        assert_eq!(reviews[2]["stateDigest"], json!(digest_v3));

        // Any actionable board state (dangling decision) wakes immediately even when unchanged.
        store
            .records
            .lock()
            .unwrap()
            .remove(&("watchdog.signals.v1".into(), "sig:gpu".into()));
        let actionable_board = json!({
            "taskKeys": ["k1"],
            "board": {
                "revision": 3,
                "updatedAt": 1_796_897_720_000i64,
                "summary": "Dangling decision",
                "tasks": [{
                    "title": "Dangling decision row",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_owner_decision",
                        "questionId": "fabricated-qid",
                        "question": "Pick option"
                    }
                }]
            }
        });
        store.records.lock().unwrap().insert(
            (
                "project.coordinator.progress.v1".into(),
                progress_key.clone(),
            ),
            (3, actionable_board),
        );
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:16:00",
            1_796_897_760_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 4);
        let digest_v4 = stored_fingerprint().expect("stored fingerprint after actionable change");
        assert_ne!(digest_v4, digest_v3);
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:17:00",
            1_796_897_820_000,
        )
        .await
        .unwrap();
        assert_eq!(
            wd_wakes(),
            4,
            "unchanged actionable board state must not wake Watchdog again"
        );
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let sched = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(sched["outcome"], json!("skipped"));
        assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));
        assert_eq!(sched["stateDigest"], json!(digest_v4));
    }

    fn watchdog_notice_records(store: &InMemoryDispatchStore, owner: i64) -> Vec<Value> {
        let prefix = format!("{owner}:");
        store
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|((ns, key), _)| ns == "watchdog.notices.v1" && key.starts_with(&prefix))
            .map(|(_, (_, value))| value.clone())
            .collect()
    }

    #[test]
    fn watchdog_action_fields_and_notice_payload_are_deterministic_and_clock_free() {
        let actionable = attention_item("/p/action", "coord-action", 1, 0, 0, 0, 2);
        let recheckable = attention_item("/p/recheck", "coord-recheck", 0, 0, 0, 2, 5);
        let attention = BoardRevivalAttention {
            projects: vec![actionable.clone(), recheckable.clone()],
        };
        let reordered = BoardRevivalAttention {
            projects: vec![recheckable.clone(), actionable.clone()],
        };
        let signals = OpenWatchdogSignals {
            total: 1,
            newest_seen_ms: 1_000,
            entries: vec![("sig:x".into(), 1_000)],
        };
        let digest = watchdog_review_state_digest(&attention, &signals);
        assert_eq!(
            digest,
            watchdog_review_state_digest(&reordered, &signals),
            "digest must be order-independent and clock-free"
        );
        let dedupe = format!("watchdog-action:{digest}");
        assert_eq!(dedupe, watchdog_owner_dedupe_key(&digest));

        let actionable_fields = watchdog_action_fields(&actionable, &digest, 9);
        assert_eq!(actionable_fields["severity"], json!("attention"));
        assert_eq!(actionable_fields["action_kind"], json!("board_revival"));
        assert_eq!(
            actionable_fields["owner_action_target"],
            json!("/p/action#coord-action")
        );
        assert_eq!(actionable_fields["dedupe_key"], json!(dedupe));
        assert_eq!(actionable_fields["projectPath"], json!("/p/action"));
        assert_eq!(actionable_fields["actionable"], json!(1));
        assert_eq!(actionable_fields["boardRevision"], json!(2));

        let recheck_fields = watchdog_action_fields(&recheckable, &digest, 9);
        assert_eq!(recheck_fields["severity"], json!("info"));
        assert_eq!(recheck_fields["action_kind"], json!("external_recheck"));
        assert_eq!(
            recheck_fields["owner_action_target"],
            json!("/p/recheck#coord-recheck")
        );

        let payload_a = watchdog_owner_notice_payload(
            &attention.projects,
            &digest,
            9,
            1,
            "2026-12-10T10:00:00",
            1_796_897_460_000,
        );
        let payload_b = watchdog_owner_notice_payload(
            &reordered.projects,
            &digest,
            9,
            1,
            "2026-12-10T10:00:00",
            1_796_897_460_000,
        );
        assert_eq!(Value::Object(payload_a.clone()), Value::Object(payload_b));
        assert_eq!(payload_a["severity"], json!("attention"));
        assert_eq!(payload_a["action_kind"], json!("board_revival"));
        assert_eq!(
            payload_a["owner_action_target"],
            json!("/p/action#coord-action")
        );
        assert_eq!(payload_a["dedupe_key"], json!(dedupe));
        assert_eq!(payload_a["actionable"], json!(1));

        let info_only = watchdog_owner_notice_payload(
            std::slice::from_ref(&recheckable),
            &digest,
            9,
            0,
            "2026-12-10T10:00:00",
            1_796_897_460_000,
        );
        assert_eq!(info_only["severity"], json!("info"));
        assert_eq!(info_only["action_kind"], json!("external_recheck"));
        assert_eq!(info_only["actionable"], json!(0));
    }

    #[tokio::test]
    async fn watchdog_actionable_wakes_once_per_digest_and_dedupes_owner_notice() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        let router_home = crate::routes::resolve_realpath_lexical(
            &data_dir.join("router").join(owner.to_string()),
        );
        let watchdog_home =
            crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
        let router_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
        );
        let wd_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
        );
        let project = "/tmp/wd_notice_actionable";
        let project_binding_key =
            format!("{owner}:{}", crate::routes::sha256_hex(project.as_bytes()));
        let progress_key =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, project);
        let actionable_board = |revision: u64| {
            json!({
                "taskKeys": ["k1"],
                "board": {
                    "revision": revision,
                    "updatedAt": 1_796_897_350_000i64,
                    "summary": "Dangling decision",
                    "tasks": [{
                        "title": "Dangling decision row",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_owner_decision",
                            "questionId": "fabricated-qid",
                            "question": "Pick option"
                        }
                    }]
                }
            })
        };
        {
            let mut recs = store.records.lock().unwrap();
            recs.insert(
                ("project.coordination.binding.v1".into(), format!("{owner}:{router_digest}")),
                (1, json!({"conversationId": "coordinator-global", "projectPath": router_home.to_string_lossy()})),
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), format!("{owner}:{wd_digest}")),
                (1, json!({"conversationId": "coordinator-watchdog", "projectPath": watchdog_home.to_string_lossy()})),
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), project_binding_key),
                (1, json!({"user_id": owner, "projectPath": project, "conversationId": "coord-actionable", "availability": "available"})),
            );
            recs.insert(
                (
                    "project.coordinator.progress.v1".into(),
                    progress_key.clone(),
                ),
                (1, actionable_board(1)),
            );
        }
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "system-9-router-watchdog-review",
            "user_id": owner,
            "system_key": "router-watchdog-review",
            "name": "Watchdog review",
            "schedule": "* * * * *",
            "task_type": "router_watchdog_review",
            "command": "Periodic Router Watchdog review",
            "enabled": true
        })];
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let wd_wakes = || {
            port.wakes
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, conv, _)| conv == "coordinator-watchdog")
                .count()
        };
        let stored_fingerprint = || {
            store
                .records
                .lock()
                .unwrap()
                .get(&("watchdog.meta.v1".into(), format!("{owner}:review_state")))
                .and_then(|(_, value)| value["fingerprint"].as_str().map(str::to_owned))
        };

        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:11:00",
            1_796_897_460_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 1);
        let digest_v1 = stored_fingerprint().expect("stored fingerprint");
        let notices = watchdog_notice_records(&store, owner);
        assert_eq!(
            notices.len(),
            1,
            "actionable watch writes exactly one owner notice"
        );
        assert_eq!(notices[0]["severity"], json!("attention"));
        assert_eq!(notices[0]["action_kind"], json!("board_revival"));
        assert_eq!(
            notices[0]["owner_action_target"],
            json!(format!("{project}#coord-actionable"))
        );
        assert_eq!(
            notices[0]["dedupe_key"],
            json!(format!("watchdog-action:{digest_v1}"))
        );
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let reviews: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .collect();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0]["severity"], json!("attention"));
        assert_eq!(reviews[0]["action_kind"], json!("board_revival"));
        assert_eq!(
            reviews[0]["owner_action_target"],
            json!(format!("{project}#coord-actionable"))
        );
        assert_eq!(
            reviews[0]["dedupe_key"],
            json!(format!("watchdog-action:{digest_v1}"))
        );
        assert_eq!(reviews[0]["stateDigest"], json!(digest_v1));

        // Same digest with actionable rows pending: skip, zero wake, zero new notice.
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:12:00",
            1_796_897_520_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 1, "same digest must never wake again");
        assert_eq!(watchdog_notice_records(&store, owner).len(), 1);
        let records = read_dispatch_lead_audit_records(&logs_dir);
        assert_eq!(
            records
                .iter()
                .filter(|r| r["kind"] == "watchdog.review")
                .count(),
            1
        );
        let sched = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(sched["outcome"], json!("skipped"));
        assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));
        assert_eq!(sched["stateDigest"], json!(digest_v1));

        // Explicit repeat of the same notice digest is a no-op (deterministic dedupe).
        let projects = vec![attention_item(project, "coord-actionable", 1, 0, 0, 0, 1)];
        record_watchdog_owner_notice(
            &routes,
            owner,
            &digest_v1,
            &projects,
            0,
            "2026-12-10T10:12:30",
            1_796_897_550_000,
        )
        .await;
        assert_eq!(
            watchdog_notice_records(&store, owner).len(),
            1,
            "duplicate dedupe_key must not write again"
        );

        // A real board change produces a new digest: one new wake and one new notice.
        store.records.lock().unwrap().insert(
            ("project.coordinator.progress.v1".into(), progress_key),
            (2, actionable_board(2)),
        );
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:13:00",
            1_796_897_580_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 2);
        let digest_v2 = stored_fingerprint().expect("stored fingerprint v2");
        assert_ne!(digest_v2, digest_v1);
        let notices = watchdog_notice_records(&store, owner);
        assert_eq!(notices.len(), 2);
        assert_eq!(
            notices[1]["dedupe_key"],
            json!(format!("watchdog-action:{digest_v2}"))
        );
        assert_eq!(notices[1]["severity"], json!("attention"));
    }

    #[tokio::test]
    async fn watchdog_recheckable_only_wakes_with_info_and_never_notifies_owner() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        let router_home = crate::routes::resolve_realpath_lexical(
            &data_dir.join("router").join(owner.to_string()),
        );
        let watchdog_home =
            crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
        let router_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
        );
        let wd_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
        );
        let project = "/tmp/wd_notice_recheckable";
        let project_binding_key =
            format!("{owner}:{}", crate::routes::sha256_hex(project.as_bytes()));
        let progress_key =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, project);
        let recheckable_board = |revision: u64| {
            json!({
                "taskKeys": ["k1"],
                "board": {
                    "revision": revision,
                    "updatedAt": 1_796_897_350_000i64,
                    "summary": "Idle external wait",
                    "tasks": [{
                        "title": "Wait for GPU slot",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "GPU 0",
                            "check": "nvidia-smi free > 40GB"
                        }
                    }]
                }
            })
        };
        {
            let mut recs = store.records.lock().unwrap();
            recs.insert(
                ("project.coordination.binding.v1".into(), format!("{owner}:{router_digest}")),
                (1, json!({"conversationId": "coordinator-global", "projectPath": router_home.to_string_lossy()})),
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), format!("{owner}:{wd_digest}")),
                (1, json!({"conversationId": "coordinator-watchdog", "projectPath": watchdog_home.to_string_lossy()})),
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), project_binding_key),
                (1, json!({"user_id": owner, "projectPath": project, "conversationId": "coord-recheckable", "availability": "available"})),
            );
            recs.insert(
                (
                    "project.coordinator.progress.v1".into(),
                    progress_key.clone(),
                ),
                (1, recheckable_board(1)),
            );
        }
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "system-9-router-watchdog-review",
            "user_id": owner,
            "system_key": "router-watchdog-review",
            "name": "Watchdog review",
            "schedule": "* * * * *",
            "task_type": "router_watchdog_review",
            "command": "Periodic Router Watchdog review",
            "enabled": true
        })];
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let wd_wakes = || {
            port.wakes
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, conv, _)| conv == "coordinator-watchdog")
                .count()
        };

        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:11:00",
            1_796_897_460_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 1, "first sight of recheckable state wakes once");
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let reviews: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .collect();
        assert_eq!(reviews.len(), 1);
        assert_eq!(
            reviews[0]["severity"],
            json!("info"),
            "recheckable-only rows are info, not attention"
        );
        assert_eq!(reviews[0]["action_kind"], json!("external_recheck"));
        assert_eq!(
            reviews[0]["owner_action_target"],
            json!(format!("{project}#coord-recheckable"))
        );
        assert!(reviews[0]["dedupe_key"]
            .as_str()
            .unwrap()
            .starts_with("watchdog-action:"));
        assert!(
            watchdog_notice_records(&store, owner).is_empty(),
            "non-actionable rows must not notify owner"
        );

        // Unchanged recheckable state: no wake, no review, no notice.
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:12:00",
            1_796_897_520_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 1);
        assert!(watchdog_notice_records(&store, owner).is_empty());
        let records = read_dispatch_lead_audit_records(&logs_dir);
        assert_eq!(
            records
                .iter()
                .filter(|r| r["kind"] == "watchdog.review")
                .count(),
            1
        );
        let sched = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));

        // Changed recheckable state still stays info and never notifies the owner.
        store.records.lock().unwrap().insert(
            ("project.coordinator.progress.v1".into(), progress_key),
            (2, recheckable_board(2)),
        );
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:13:00",
            1_796_897_580_000,
        )
        .await
        .unwrap();
        assert_eq!(wd_wakes(), 2);
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let reviews: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .collect();
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[1]["severity"], json!("info"));
        assert_eq!(reviews[1]["action_kind"], json!("external_recheck"));
        assert!(watchdog_notice_records(&store, owner).is_empty());
    }

    #[tokio::test]
    async fn scheduler_sweep_skips_claim_when_cron_occurrence_already_executed() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        // Cron matches 10:15; last_run belongs to this same occurrence (the
        // claim interval has already elapsed, so only occurrence semantics
        // prevent a duplicate claim of the 10:15 occurrence).
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "system-9-router-watchdog-review",
            "user_id": owner,
            "system_key": "router-watchdog-review",
            "name": "Watchdog review",
            "schedule": "* * * * *",
            "task_type": "router_watchdog_review",
            "command": "Periodic Router Watchdog review",
            "enabled": true,
            "last_run": "2026-12-10T10:15:00"
        })];
        store
            .claim_refused
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });

        let before_cmds = store.commands.lock().unwrap().len();
        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:15:58",
            1_796_897_758_000,
        )
        .await
        .unwrap();
        assert_eq!(
            executed, 0,
            "already-executed occurrence must not be re-claimed"
        );

        let commands = store.commands.lock().unwrap();
        let new_cmds: Vec<_> = commands.iter().skip(before_cmds).collect();
        assert!(
            !new_cmds
                .iter()
                .any(|(op, _)| op == "scheduler.task.claim_due"),
            "already-executed occurrence must not issue a claim RPC: {new_cmds:?}"
        );
        drop(commands);

        let records = read_dispatch_lead_audit_records(&logs_dir);
        assert!(
            !records.iter().any(|r| r["kind"] == "scheduler.task"),
            "already-executed occurrence must not emit scheduler audit noise: {records:?}"
        );
    }

    #[test]
    fn scheduler_cron_occurrence_already_claimed_ignores_non_canonical_once_and_missing_fields() {
        let schedule = "* * * * *";
        let task = json!({"last_run": "2026-12-10T10:15:00"});
        // Canonical same-occurrence claim suppresses even after the interval elapsed.
        assert!(cron_occurrence_already_claimed(
            &task,
            "command",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:58"
        ));
        // Non-canonical occurrence strings are never treated as a match.
        for bad_occurrence in [
            "",
            "2026-12-10T10:15:00",
            "2026-12-10 10:15",
            "not-a-minute",
            "2026-13-40T10:15",
        ] {
            assert!(
                !cron_occurrence_already_claimed(
                    &task,
                    "command",
                    schedule,
                    bad_occurrence,
                    "2026-12-10T10:15:30"
                ),
                "non-canonical occurrence {bad_occurrence:?} must not match"
            );
        }
        // A minute key that is not this schedule's slot must not match.
        assert!(!cron_occurrence_already_claimed(
            &task,
            "command",
            "7,37 * * * *",
            "2026-12-10T10:15",
            "2026-12-10T10:15:30"
        ));
        // Missing or unparseable claim timestamps never skip.
        assert!(!cron_occurrence_already_claimed(
            &json!({}),
            "command",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:30"
        ));
        assert!(!cron_occurrence_already_claimed(
            &json!({"last_run": "not-a-timestamp"}),
            "command",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:30"
        ));
        // `once:` and `@once:` schedules keep their own due/claim guards.
        assert!(!cron_occurrence_already_claimed(
            &task,
            "command",
            "once:2026-12-10 10:15",
            "once:2026-12-10 10:15",
            "2026-12-10T10:15:30"
        ));
        assert!(!cron_occurrence_already_claimed(
            &task,
            "command",
            "@once:1796897700000",
            "@once:1796897700000",
            "2026-12-10T10:15:30"
        ));
        // A different occurrence is claimable once the 55s interval elapsed...
        let previous = json!({"last_run": "2026-12-10T10:14:00"});
        assert!(!cron_occurrence_already_claimed(
            &previous,
            "command",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:00"
        ));
        // ...but stays skipped while the minimum claim interval has not elapsed.
        assert!(cron_occurrence_already_claimed(
            &json!({"last_run": "2026-12-10T10:14:30"}),
            "command",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:00"
        ));
        // Manual command runs have a manual execution marker and never hide a
        // real cron occurrence once the interval has elapsed.
        let manual = json!({
            "last_run": "2026-12-10T10:15:00",
            "last_execution_task_id": "sched-cmd-manual:t:abc"
        });
        assert!(!cron_occurrence_already_claimed(
            &manual,
            "command",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:55"
        ));
        assert!(cron_occurrence_already_claimed(
            &manual,
            "command",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:54"
        ));
        // Agent tasks read `last_poll_at`, never `last_run`.
        let agent = json!({
            "last_poll_at": "2026-12-10T10:15:00",
            "last_run": "2026-12-10T10:14:00"
        });
        assert!(cron_occurrence_already_claimed(
            &agent,
            "agent",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:58"
        ));
        assert!(!cron_occurrence_already_claimed(
            &json!({"last_run": "2026-12-10T10:15:00"}),
            "agent",
            schedule,
            "2026-12-10T10:15",
            "2026-12-10T10:15:30"
        ));
    }

    #[tokio::test]
    async fn scheduler_sweep_skips_cross_minute_claim_until_interval_elapses() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        // Last claim belongs to the 10:15 occurrence at 10:15:50. The next
        // minute's occurrence (10:16) is due, but the 55 s claim interval
        // still has not elapsed at 10:16:20.
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "t-cmd-cross-minute",
            "user_id": owner,
            "name": "Cross-minute command",
            "schedule": "* * * * *",
            "task_type": "command",
            "command": "true",
            "enabled": true,
            "last_run": "2026-12-10T10:15:50"
        })];
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });

        let before_cmds = store.commands.lock().unwrap().len();
        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:16:20",
            1_796_897_780_000,
        )
        .await
        .unwrap();
        assert_eq!(
            executed, 0,
            "cross-minute claim inside the 55s interval must not be attempted"
        );
        {
            let commands = store.commands.lock().unwrap();
            let new_cmds: Vec<_> = commands.iter().skip(before_cmds).collect();
            assert!(
                !new_cmds
                    .iter()
                    .any(|(op, _)| op == "scheduler.task.claim_due"),
                "claim inside the interval must not issue a claim RPC: {new_cmds:?}"
            );
        }
        let records = read_dispatch_lead_audit_records(&logs_dir);
        assert!(
            !records.iter().any(|r| r["kind"] == "scheduler.task"),
            "claim inside the interval must not emit scheduler audit noise: {records:?}"
        );

        // At exactly 55 s after the previous claim the new occurrence is
        // claimable; the boundary matches the claim layer's `elapsed < 55 s`
        // refusal rule.
        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:16:45",
            1_796_897_805_000,
        )
        .await
        .unwrap();
        assert_eq!(
            executed, 1,
            "new occurrence must be claimed once the 55s interval elapses"
        );
        {
            let commands = store.commands.lock().unwrap();
            let new_cmds: Vec<_> = commands.iter().skip(before_cmds).collect();
            assert!(
                new_cmds
                    .iter()
                    .any(|(op, p)| op == "scheduler.task.claim_due"
                        && p["task_id"] == "t-cmd-cross-minute"
                        && p["now"] == "2026-12-10T10:16:45"),
                "boundary claim RPC must be issued: {new_cmds:?}"
            );
        }
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let executed_record = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .expect("executed scheduler record");
        assert_eq!(executed_record["occurrence"], json!("2026-12-10T10:16"));
        assert_eq!(executed_record["outcome"], json!("executed"));
    }

    #[tokio::test]
    async fn scheduler_sweep_claims_cron_after_manual_run_updated_last_run() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        // A manual `/trigger` of a command task records its result (updating
        // `last_run`) without claiming the cron occurrence. The 10:15 cron
        // occurrence must still execute when the sweep reaches it.
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "t-cmd-manual",
            "user_id": owner,
            "name": "Manual command",
            "schedule": "* * * * *",
            "task_type": "command",
            "command": "true",
            "enabled": true,
            "last_run": "2026-12-10T10:15:00",
            "last_result": "manual ok",
            "last_status": "ok",
            "run_count": 1,
            "execution_count": 1,
            "last_execution_at": "2026-12-10T10:15:00",
            "last_execution_task_id": "sched-cmd-manual:t-cmd-manual:abc123",
            "last_execution_status": "ok"
        })];
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });

        let before_cmds = store.commands.lock().unwrap().len();
        // Still inside the claim layer's 55s interval since the manual run:
        // no claim RPC is issued.
        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:15:30",
            1_796_897_730_000,
        )
        .await
        .unwrap();
        assert_eq!(executed, 0);
        {
            let commands = store.commands.lock().unwrap();
            assert!(
                !commands
                    .iter()
                    .skip(before_cmds)
                    .any(|(op, _)| op == "scheduler.task.claim_due"),
                "claim inside the interval must not issue a claim RPC: {commands:?}"
            );
        }

        // At 55s after the manual run the manual `last_run` must not be
        // mistaken for a cron claim of the 10:15 occurrence.
        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:15:55",
            1_796_897_755_000,
        )
        .await
        .unwrap();
        assert_eq!(
            executed, 1,
            "manual last_run must not hide the real 10:15 cron occurrence"
        );
        {
            let commands = store.commands.lock().unwrap();
            assert!(
                commands
                    .iter()
                    .skip(before_cmds)
                    .any(|(op, p)| op == "scheduler.task.claim_due"
                        && p["task_id"] == "t-cmd-manual"
                        && p["now"] == "2026-12-10T10:15:55"),
                "cron occurrence must issue a claim RPC: {commands:?}"
            );
        }
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let executed_record = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .expect("executed scheduler record");
        assert_eq!(executed_record["occurrence"], json!("2026-12-10T10:15"));
        assert_eq!(executed_record["outcome"], json!("executed"));
    }

    #[tokio::test]
    async fn scheduler_sweep_agent_claim_uses_last_poll_at_not_last_run() {
        // Agent lane claims are recorded in `last_poll_at`; a same-occurrence
        // `last_poll_at` (beyond the 55s interval) still suppresses the claim.
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "t-agent-polled",
            "user_id": owner,
            "name": "Agent polled",
            "schedule": "* * * * *",
            "task_type": "agent",
            "command": "Check",
            "target_conv_id": "conv-ordinary",
            "enabled": true,
            "last_run": "2026-12-10T10:14:00",
            "last_poll_at": "2026-12-10T10:15:00"
        })];
        store
            .claim_refused
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let before_cmds = store.commands.lock().unwrap().len();
        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:15:58",
            1_796_897_758_000,
        )
        .await
        .unwrap();
        assert_eq!(executed, 0);
        {
            let commands = store.commands.lock().unwrap();
            assert!(
                !commands
                    .iter()
                    .skip(before_cmds)
                    .any(|(op, _)| op == "scheduler.task.claim_due"),
                "agent last_poll_at must suppress the already-claimed occurrence: {commands:?}"
            );
        }
        let records = read_dispatch_lead_audit_records(&logs_dir);
        assert!(!records.iter().any(|r| r["kind"] == "scheduler.task"));

        // Conversely a same-minute `last_run` (non-claim path) without
        // `last_poll_at` must not suppress the agent's real cron occurrence.
        let store2 = Arc::new(InMemoryDispatchStore::new());
        let tmp2 = tempfile::tempdir().expect("tempdir");
        let data_dir2 = tmp2.path().to_path_buf();
        let logs_dir2 = data_dir2.join("logs");
        store2.conversations.lock().unwrap().insert(
            "conv-ordinary".into(),
            json!({"metadata": {"settings": {"model": "m"}}}),
        );
        *store2.tasks.lock().unwrap() = vec![json!({
            "id": "t-agent-last-run-only",
            "user_id": owner,
            "name": "Agent last_run only",
            "schedule": "* * * * *",
            "task_type": "agent",
            "command": "Check",
            "target_conv_id": "conv-ordinary",
            "enabled": true,
            "last_run": "2026-12-10T10:15:00"
        })];
        let routes2 = NativeRoutes::with_store(store2.clone())
            .with_data_dir(&data_dir2)
            .with_logs_dir(&logs_dir2);
        let port2 = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let executed = sweep_due_router_scheduler_tasks_at_settled(
            &routes2,
            owner,
            port2.clone(),
            "2026-12-10T10:15:30",
            1_796_897_730_000,
        )
        .await
        .unwrap();
        assert_eq!(
            executed, 1,
            "agent occurrence must not be skipped from non-poll last_run"
        );
        let commands = store2.commands.lock().unwrap();
        let claim = commands
            .iter()
            .find(|(op, p)| {
                op == "scheduler.task.claim_due" && p["task_id"] == "t-agent-last-run-only"
            })
            .expect("agent poll-lane claim RPC");
        assert_eq!(claim.1["lane"], json!("poll"));
    }

    #[tokio::test]
    async fn scheduler_sweep_emits_structured_records_for_idle_busy_noop_claim_and_write_failures()
    {
        let store = Arc::new(InMemoryDispatchStore::new());
        let data_dir =
            std::env::temp_dir().join(format!("tofu-sched-records-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data_dir);
        let logs_dir = data_dir.join("logs");
        let _ = std::fs::create_dir_all(&data_dir);
        let owner = 9i64;
        let router_home = crate::routes::resolve_realpath_lexical(
            &data_dir.join("router").join(owner.to_string()),
        );
        let watchdog_home =
            crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
        let router_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
        );
        let wd_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
        );
        {
            let mut recs = store.records.lock().unwrap();
            recs.insert(("project.coordination.binding.v1".into(), format!("{owner}:{router_digest}")), (1, json!({"conversationId": "coordinator-global", "projectPath": router_home.to_string_lossy()})));
            recs.insert(("project.coordination.binding.v1".into(), format!("{owner}:{wd_digest}")), (1, json!({"conversationId": "coordinator-watchdog", "projectPath": watchdog_home.to_string_lossy()})));
        }
        let stalled_project = "/tmp/wd_records_stalled";
        let stalled_binding_key = format!(
            "{owner}:{}",
            crate::routes::sha256_hex(stalled_project.as_bytes())
        );
        store.records.lock().unwrap().insert(
            ("project.coordination.binding.v1".into(), stalled_binding_key),
            (1, json!({"user_id": owner, "projectPath": stalled_project, "conversationId": "coord-stalled", "availability": "available"})),
        );
        let head_key =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, stalled_project);
        store.records.lock().unwrap().insert(
            ("project.coordinator.progress.v1".into(), head_key),
            (1, json!({
                "taskKeys": ["k1", "k2", "k3", "k4"],
                "board": {"revision": 1, "updatedAt": 1_796_897_300_000i64, "summary": "Stranded rows", "tasks": [
                    {"title": "Dangling", "status": "pending", "blocker": {"kind": "needs_owner_decision", "questionId": "fabricated-qid", "question": "Pick"}},
                    {"title": "Orphaned", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-dead-99"}},
                    {"title": "GPU wait", "status": "pending", "blocker": {"kind": "needs_external_resource", "resource": "GPU 0", "check": "nvidia-smi free > 40GB"}},
                    {"title": "Owner choice", "status": "pending", "blocker": {"kind": "needs_external_resource", "resource": "Owner choice", "check": "owner 在本对话的答复", "ownerAction": "在本对话回答：选 A 还是 B"}}
                ]}
            })),
        );
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "system-9-router-watchdog-review", "user_id": owner, "system_key": "router-watchdog-review",
            "name": "Watchdog review", "schedule": "* * * * *", "task_type": "router_watchdog_review",
            "command": "Periodic Router Watchdog review", "enabled": true
        })];
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });

        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:11:00",
            1_796_897_460_000,
        )
        .await
        .unwrap();
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let executed = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .expect("executed watchdog record");
        assert_eq!(
            executed["task_id"],
            json!("system-9-router-watchdog-review")
        );
        assert_eq!(executed["taskType"], json!("router_watchdog_review"));
        assert_eq!(executed["occurrence"], json!("2026-12-10T10:11"));
        assert_eq!(executed["outcome"], json!("executed"));
        assert_eq!(executed["reasonCode"], json!("wake_dispatched"));
        assert_eq!(executed["targetConv"], json!("coordinator-watchdog"));
        let executed_key = executed["wakeKey"].as_str().expect("wakeKey");
        assert!(executed_key.starts_with("sched-wake:system-9-router-watchdog-review:"));
        let review = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "watchdog.review")
            .expect("watchdog.review record");
        assert_eq!(review["projectPath"], json!(stalled_project));
        assert_eq!(review["conversationId"], json!("coord-stalled"));
        assert_eq!(review["actionable"], json!(2));
        assert_eq!(review["recheckable"], json!(1));
        assert_eq!(review["revivable"], json!(3));
        assert_eq!(review["danglingDecision"], json!(1));
        assert_eq!(review["orphanedDispatch"], json!(1));
        assert_eq!(review["readyToDispatch"], json!(0));
        assert_eq!(review["recheckableExternalWait"], json!(1));
        assert_eq!(review["taskCount"], json!(4));
        assert_eq!(review["taskKeyCount"], json!(4));
        assert_eq!(review["openSignals"], json!(0));
        let wake = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "coordinator.wake")
            .expect("dispatched wake record");
        assert_eq!(wake["outcome"], json!("dispatched"));
        assert_eq!(wake["targetConv"], json!("coordinator-watchdog"));
        assert_eq!(wake["wakeKey"], json!(executed_key));
        assert_eq!(wake["reason"], json!("watchdog_review"));

        store.active_jobs.lock().unwrap().push(json!({
            "taskId": "conversation-attempt:stalled-busy-1",
            "taskKind": "conversation-attempt",
            "status": "running",
            "payload": {"conversationId": "coord-stalled"},
        }));
        let review_count_before = records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .count();
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:12:00",
            1_796_897_520_000,
        )
        .await
        .unwrap();
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let skipped = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .expect("skipped record");
        assert_eq!(skipped["outcome"], json!("skipped"));
        assert_eq!(skipped["reasonCode"], json!("watchdog_no_attention"));
        assert_eq!(skipped["targetConv"], Value::Null);
        assert_eq!(skipped["wakeKey"], Value::Null);
        assert_eq!(
            records
                .iter()
                .filter(|r| r["kind"] == "watchdog.review")
                .count(),
            review_count_before
        );

        store.active_jobs.lock().unwrap().clear();
        *port.wake_outcome.lock().unwrap() = CoordinatorWakeOutcome::Noop;
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:13:00",
            1_796_897_580_000,
        )
        .await
        .unwrap();
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let noop_task = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(noop_task["outcome"], json!("executed"));
        assert_eq!(noop_task["reasonCode"], json!("wake_noop"));
        let noop_wake = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "coordinator.wake")
            .unwrap();
        assert_eq!(noop_wake["outcome"], json!("noop"));
        assert_eq!(noop_wake["targetConv"], json!("coordinator-watchdog"));
        assert_eq!(noop_wake["reason"], json!("watchdog_review"));

        store
            .claim_refused
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:14:00",
            1_796_897_640_000,
        )
        .await
        .unwrap();
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let refused = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(refused["outcome"], json!("claim-refused"));
        assert_eq!(refused["reasonCode"], json!("claim_not_granted"));

        store
            .claim_refused
            .store(false, std::sync::atomic::Ordering::SeqCst);
        store
            .fail_scheduler_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *port.wake_outcome.lock().unwrap() = CoordinatorWakeOutcome::Dispatched;
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:15:00",
            1_796_897_700_000,
        )
        .await
        .unwrap();
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let failed = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .unwrap();
        assert_eq!(failed["outcome"], json!("record-write-failed"));
        assert_eq!(failed["reasonCode"], json!("record_write_failed"));
        assert!(failed["recordError"]
            .as_str()
            .is_some_and(|e| e.contains("scheduler.task.record_result")));
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn builtin_scheduler_runners_surface_record_put_failures() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let data_dir = std::env::temp_dir().join(format!(
            "tofu-sched-record-put-fail-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&data_dir);
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let owner = 9i64;
        store.records.lock().unwrap().insert(
            ("router.proactive.held.v1".into(), format!("{owner}:held-1")),
            (
                1,
                json!({
                    "kind": "question",
                    "held_at": 1_796_890_000_000i64,
                    "released": false,
                    "payload": {"question": "Ship hotfix?", "blocking": false}
                }),
            ),
        );
        store
            .fail_record_puts
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let now_iso = "2026-12-10T10:05:00";
        let now_ms = 1_796_897_100_000i64;

        let (ok, summary) = run_proactive_digest_task(&routes, owner, now_iso, now_ms).await;
        assert!(!ok, "digest must surface record.put failure: {summary}");
        assert!(
            summary.contains("Proactive digest persistence failed"),
            "{summary}"
        );
        assert!(summary.contains("injected record.put failure"), "{summary}");

        let (ok, summary) = run_proactive_quiet_release_task(&routes, owner, now_iso, now_ms).await;
        assert!(
            !ok,
            "quiet release must surface record.put failure: {summary}"
        );
        assert!(summary.contains("Quiet-hours release failed"), "{summary}");
        assert!(summary.contains("injected record.put failure"), "{summary}");

        let (ok, summary) = run_provider_probe_daily_task(&routes, owner, now_iso).await;
        assert!(
            !ok,
            "provider probe must surface record.put failure: {summary}"
        );
        assert!(
            summary.contains("Provider health audit failed to persist receipt"),
            "{summary}"
        );
        assert!(summary.contains("injected record.put failure"), "{summary}");

        let (ok, summary) = run_daily_optimizer_task(&routes, owner, now_iso).await;
        assert!(
            !ok,
            "daily optimizer must surface record.put failure: {summary}"
        );
        assert!(
            summary.contains("Daily optimizer failed to persist receipt"),
            "{summary}"
        );
        assert!(summary.contains("injected record.put failure"), "{summary}");

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    const GOAL_GAP_GREEN_TEX: &str = r#"\documentclass[10pt,twocolumn]{article}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\usepackage{icml2026}
\title{Deterministic Submission Readiness}
\author{Anonymous}
\begin{document}
\maketitle
\begin{abstract}
We present a deterministic submission readiness projection for research manuscripts with hyperparameter reporting.
\end{abstract}
\section{Introduction}
This paper evaluates readiness using reproducible batch size and random seed reporting.
Figure~\ref{fig:overview} summarizes the deterministic readiness pipeline.
\begin{figure}[t]
\begin{tikzpicture}
\node[font=\small] {Encoder};
\end{tikzpicture}
\caption{Deterministic readiness overview.}
\label{fig:overview}
\end{figure}
\label{tofu-pipeline-body-end}
\bibliography{refs}
\end{document}
"#;

    fn write_goal_gap_paper(project_dir: &std::path::Path, tex: &str) {
        std::fs::create_dir_all(project_dir).expect("mkdir paper project");
        std::fs::write(project_dir.join("main.tex"), tex).expect("write main.tex");
        std::fs::write(project_dir.join("refs.bib"), "").expect("write refs.bib");
        std::fs::create_dir_all(project_dir.join(".tofu")).expect("mkdir .tofu");
        std::fs::write(
            project_dir.join(".tofu_paper_meta.json"),
            r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#,
        )
        .expect("write meta");
    }

    fn goal_gap_red_tex() -> String {
        GOAL_GAP_GREEN_TEX.replace("\\begin{document}", "\\linespread{0.9}\n\\begin{document}")
    }

    fn goal_gap_amber_tex() -> String {
        GOAL_GAP_GREEN_TEX.replace("\\usepackage{microtype}\n", "")
    }

    fn seed_watchdog_review_environment(
        store: &Arc<InMemoryDispatchStore>,
        owner: i64,
        data_dir: &std::path::Path,
        project_bindings: &[(&str, &str)],
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let router_home = crate::routes::resolve_realpath_lexical(
            &data_dir.join("router").join(owner.to_string()),
        );
        let watchdog_home =
            crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
        let router_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
        );
        let wd_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
        );
        {
            let mut recs = store.records.lock().unwrap();
            recs.insert(
                (
                    "project.coordination.binding.v1".into(),
                    format!("{owner}:{router_digest}"),
                ),
                (
                    1,
                    json!({
                        "conversationId": "coordinator-global",
                        "projectPath": router_home.to_string_lossy(),
                    }),
                ),
            );
            recs.insert(
                (
                    "project.coordination.binding.v1".into(),
                    format!("{owner}:{wd_digest}"),
                ),
                (
                    1,
                    json!({
                        "conversationId": "coordinator-watchdog",
                        "projectPath": watchdog_home.to_string_lossy(),
                    }),
                ),
            );
            for (project, conversation_id) in project_bindings {
                let project = crate::routes::normalize_project_path(project);
                let binding_key =
                    format!("{owner}:{}", crate::routes::sha256_hex(project.as_bytes()));
                recs.insert(
                    ("project.coordination.binding.v1".into(), binding_key),
                    (
                        1,
                        json!({
                            "user_id": owner,
                            "projectPath": project,
                            "conversationId": conversation_id,
                            "availability": "available",
                        }),
                    ),
                );
            }
        }
        *store.tasks.lock().unwrap() = vec![json!({
            "id": format!("system-{owner}-router-watchdog-review"),
            "user_id": owner,
            "system_key": "router-watchdog-review",
            "name": "Watchdog review",
            "schedule": "* * * * *",
            "task_type": "router_watchdog_review",
            "command": "Periodic Router Watchdog review",
            "enabled": true,
        })];
        (router_home, watchdog_home)
    }

    fn stored_watchdog_review_fingerprint(
        store: &Arc<InMemoryDispatchStore>,
        owner: i64,
    ) -> Option<String> {
        store
            .records
            .lock()
            .unwrap()
            .get(&("watchdog.meta.v1".into(), format!("{owner}:review_state")))
            .and_then(|(_, value)| value["fingerprint"].as_str().map(str::to_owned))
    }

    fn clear_watchdog_review_fingerprint(store: &Arc<InMemoryDispatchStore>, owner: i64) {
        store
            .records
            .lock()
            .unwrap()
            .remove(&("watchdog.meta.v1".into(), format!("{owner}:review_state")));
    }

    #[tokio::test]
    async fn goal_gap_wakes_once_for_completed_board_red_paper_and_rewakes_only_on_state_change() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        let project_dir = data_dir.join("paper_project");
        write_goal_gap_paper(&project_dir, &goal_gap_red_tex());
        let project = crate::routes::normalize_project_path(
            &std::fs::canonicalize(&project_dir)
                .expect("canonical project")
                .to_string_lossy(),
        );
        seed_watchdog_review_environment(
            &store,
            owner,
            &data_dir,
            &[(project.as_str(), "coord-red")],
        );
        let progress_key =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, &project);
        store.records.lock().unwrap().insert(
            (
                "project.coordinator.progress.v1".into(),
                progress_key.clone(),
            ),
            (
                1,
                json!({
                    "taskKeys": ["k1"],
                    "board": {
                        "revision": 7,
                        "updatedAt": 1_796_897_350_000i64,
                        "summary": "Completed work",
                        "tasks": [{
                            "title": "Draft the manuscript",
                            "status": "completed",
                            "evidence": "verified: draft complete"
                        }]
                    }
                }),
            ),
        );
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let goal_wakes = || {
            port.wakes
                .lock()
                .unwrap()
                .iter()
                .filter(|(project_arg, conv, brief)| {
                    project_arg == &project
                        && conv == "coord-red"
                        && brief.contains("[Paper goal gap]")
                })
                .count()
        };

        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:11:00",
            1_796_897_460_000,
        )
        .await
        .unwrap();
        assert_eq!(
            goal_wakes(),
            1,
            "completed board + red paper must wake the project Coordinator once"
        );
        {
            let wakes = port.wakes.lock().unwrap();
            let (_, conv, brief) = wakes.last().expect("goal-gap wake");
            assert_eq!(conv, "coord-red");
            assert!(brief.contains("verdict is red"), "brief: {brief}");
            assert!(brief.contains("blocking_gaps:"), "brief: {brief}");
            assert!(brief.contains("next_actions:"), "brief: {brief}");
            assert!(brief.contains(&project), "brief: {brief}");
        }
        let digest_red = stored_watchdog_review_fingerprint(&store, owner).expect("fingerprint");
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let review = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "watchdog.review")
            .expect("goal-gap watchdog review record");
        assert_eq!(review["action_kind"], json!("goal_gap"));
        assert_eq!(review["severity"], json!("attention"));
        assert_eq!(review["goalVerdict"], json!("red"));
        assert!(review["goalBlockingGaps"]
            .as_array()
            .is_some_and(|gaps| !gaps.is_empty()));
        assert!(review["goalNextActions"]
            .as_array()
            .is_some_and(|actions| !actions.is_empty()));
        assert_eq!(review["stateDigest"], json!(digest_red));
        let wake_record = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "coordinator.wake")
            .expect("coordinator wake record");
        assert_eq!(wake_record["reason"], json!("goal_gap"));
        assert_eq!(wake_record["targetConv"], json!("coord-red"));

        // Same red state on the second periodic evaluation must not re-wake.
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:12:00",
            1_796_897_520_000,
        )
        .await
        .unwrap();
        assert_eq!(goal_wakes(), 1, "unchanged goal state must never re-wake");
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let skipped = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .expect("skipped scheduler record");
        assert_eq!(skipped["reasonCode"], json!("watchdog_state_unchanged"));

        // A real readiness state change (red -> amber) produces a new digest and wakes.
        write_goal_gap_paper(&project_dir, &goal_gap_amber_tex());
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:13:00",
            1_796_897_580_000,
        )
        .await
        .unwrap();
        assert_eq!(goal_wakes(), 2, "changed blocker state must wake");
        {
            let wakes = port.wakes.lock().unwrap();
            let (_, conv, brief) = wakes.last().expect("amber goal-gap wake");
            assert_eq!(conv, "coord-red");
            assert!(brief.contains("verdict is amber"), "brief: {brief}");
        }
        let digest_amber = stored_watchdog_review_fingerprint(&store, owner).expect("fingerprint");
        assert_ne!(digest_red, digest_amber);

        // Green verdict means the objective is met: no goal-gap wake.
        write_goal_gap_paper(&project_dir, GOAL_GAP_GREEN_TEX);
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:14:00",
            1_796_897_640_000,
        )
        .await
        .unwrap();
        assert_eq!(goal_wakes(), 2, "green verdict must not wake");
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let skipped = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .expect("green scheduler record");
        assert_eq!(skipped["reasonCode"], json!("watchdog_no_attention"));
    }

    #[tokio::test]
    async fn goal_gap_wakes_empty_board_and_skips_live_conversation_and_owner_only_waits() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 9i64;
        let project_dir = data_dir.join("empty_board_paper");
        write_goal_gap_paper(&project_dir, &goal_gap_red_tex());
        let project = crate::routes::normalize_project_path(
            &std::fs::canonicalize(&project_dir)
                .expect("canonical project")
                .to_string_lossy(),
        );
        seed_watchdog_review_environment(
            &store,
            owner,
            &data_dir,
            &[(project.as_str(), "coord-empty")],
        );
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let goal_wakes = || {
            port.wakes
                .lock()
                .unwrap()
                .iter()
                .filter(|(project_arg, conv, brief)| {
                    project_arg == &project
                        && conv == "coord-empty"
                        && brief.contains("[Paper goal gap]")
                })
                .count()
        };

        // Empty board (no progress record at all) + red paper wakes once.
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T11:11:00",
            1_796_901_060_000,
        )
        .await
        .unwrap();
        assert_eq!(goal_wakes(), 1, "empty board + red paper must wake once");

        // A live Conversation for the bound project suppresses the goal-gap wake.
        store.active_jobs.lock().unwrap().push(json!({
            "taskId": "conversation-attempt:goal-gap-live-1",
            "taskKind": "conversation-attempt",
            "status": "running",
            "payload": {"conversationId": "coord-empty"},
        }));
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T11:12:00",
            1_796_901_120_000,
        )
        .await
        .unwrap();
        assert_eq!(
            goal_wakes(),
            1,
            "live active Conversation must suppress the goal-gap wake"
        );
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let skipped = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .expect("live skip scheduler record");
        assert_eq!(skipped["reasonCode"], json!("watchdog_no_attention"));

        // Once the live work ends, the same unchanged red goal wakes again because
        // the previous observation stored no goal-gap attention.
        store.active_jobs.lock().unwrap().clear();
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T11:13:00",
            1_796_901_180_000,
        )
        .await
        .unwrap();
        assert_eq!(
            goal_wakes(),
            2,
            "idle project re-wakes after live work ends"
        );

        // A pending owner-only wait owns the project's attention: no goal-gap wake.
        let progress_key =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, &project);
        store.records.lock().unwrap().insert(
            ("project.coordinator.progress.v1".into(), progress_key),
            (
                1,
                json!({
                    "taskKeys": ["owner-wait"],
                    "board": {
                        "revision": 3,
                        "updatedAt": 1_796_901_200_000i64,
                        "summary": "Waiting for the owner's choice",
                        "tasks": [{
                            "title": "Owner chooses arming flag",
                            "status": "pending",
                            "blocker": {
                                "kind": "needs_external_resource",
                                "resource": "Owner choice",
                                "check": "owner 在本对话的答复",
                                "ownerAction": "在本对话回答：选 A 还是 B"
                            }
                        }]
                    }
                }),
            ),
        );
        clear_watchdog_review_fingerprint(&store, owner);
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T11:14:00",
            1_796_901_240_000,
        )
        .await
        .unwrap();
        assert_eq!(
            goal_wakes(),
            2,
            "owner-only pending blocker must suppress the goal-gap wake"
        );
        let records = read_dispatch_lead_audit_records(&logs_dir);
        let skipped = records
            .iter()
            .rev()
            .find(|r| r["kind"] == "scheduler.task")
            .expect("owner-only skip scheduler record");
        assert_eq!(skipped["reasonCode"], json!("watchdog_no_attention"));
    }

    #[tokio::test]
    async fn track_c4_once_last_run_dependency_evidence_code_goal_gap_and_stalled_attention() {
        let store = Arc::new(InMemoryDispatchStore::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let logs_dir = data_dir.join("logs");
        let owner = 19i64;
        let router_home = crate::routes::resolve_realpath_lexical(
            &data_dir.join("router").join(owner.to_string()),
        );
        let watchdog_home =
            crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
        let router_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
        );
        let wd_digest = crate::routes::sha256_hex(
            crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
        );

        // 1. `@once:` task with non-empty `last_run` must NOT re-enter due_items or emit claim_not_granted!
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "once-already-claimed",
            "user_id": owner,
            "name": "Watchdog recheck once",
            "schedule": "@once:1796897000000",
            "task_type": "agent",
            "command": "noop",
            "enabled": true,
            "run_count": 0,
            "last_run": "2026-12-10T10:10:00Z"
        })];
        store
            .claim_refused
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_logs_dir(&logs_dir);
        let port = Arc::new(RecordingPort {
            spawned: Default::default(),
            wakes: Default::default(),
            wake_error: None,
            wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
        });
        let ran = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:11:00",
            1_796_897_460_000,
        )
        .await
        .unwrap();
        assert_eq!(ran, 0, "claimed @once: task with last_run must not re-fire");
        let audit = read_dispatch_lead_audit_records(&logs_dir);
        assert!(
            !audit
                .iter()
                .any(|r| r["reasonCode"] == json!("claim_not_granted")),
            "claimed @once: task must not spam claim_not_granted: {audit:?}"
        );
        store
            .claim_refused
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // 2. Real evidence_rows + dependency_phases in inspect_board_revival_attention:
        //    blocked_by_dependency whose upstream assignment completed promotes to ready_to_dispatch,
        //    and unlinked in_progress surfaces as unverified_in_progress!
        let dep_proj = tmp.path().join("dep-proj");
        std::fs::create_dir_all(&dep_proj).unwrap();
        let dep_proj_str = crate::routes::normalize_project_path(&dep_proj.to_string_lossy());
        let dep_bind_key = format!(
            "{owner}:{}",
            crate::routes::sha256_hex(dep_proj_str.as_bytes())
        );
        let dep_board_key =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, &dep_proj_str);

        // 3. Code-repo goal gap detection: idle code repo with empty/terminal board,
        //    0 live workers, and 1 unreviewed completed worker + 1 ahead integration ref!
        let code_proj = tmp.path().join("code-repo");
        std::fs::create_dir_all(&code_proj).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&code_proj)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.test"]);
        std::fs::write(code_proj.join("lib.rs"), "pub fn a() {}\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "base"]);
        run_git(&["checkout", "-b", "worker/asgn-code-1"]);
        std::fs::write(code_proj.join("feat.rs"), "pub fn b() {}\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "feat"]);
        run_git(&["checkout", "main"]);
        let int_land = tofu_project::git_landing_engine::land_to_integration_ref(
            &code_proj,
            "worker/asgn-code-1",
            "",
        )
        .unwrap();
        assert_eq!(int_land["status"], json!("landed_integration"));
        let code_proj_str = crate::routes::normalize_project_path(&code_proj.to_string_lossy());
        let code_bind_key = format!(
            "{owner}:{}",
            crate::routes::sha256_hex(code_proj_str.as_bytes())
        );
        let code_board_key =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, &code_proj_str);

        {
            let mut recs = store.records.lock().unwrap();
            recs.insert(
                ("project.coordination.binding.v1".into(), format!("{owner}:{router_digest}")),
                (1, json!({"conversationId": "coord-router", "projectPath": router_home.to_string_lossy()})),
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), format!("{owner}:{wd_digest}")),
                (1, json!({"conversationId": "coord-wd", "projectPath": watchdog_home.to_string_lossy()})),
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), dep_bind_key),
                (1, json!({"user_id": owner, "projectPath": dep_proj_str, "conversationId": "coord-dep", "availability": "available"})),
            );
            recs.insert(
                ("project.coordinator.progress.v1".into(), dep_board_key),
                (
                    1,
                    json!({
                        "taskKeys": ["kd1", "kd2"],
                        "board": {
                            "revision": 1,
                            "tasks": [
                                {
                                    "title": "Downstream after done dep",
                                    "status": "pending",
                                    "blocker": {
                                        "kind": "blocked_by_dependency",
                                        "assignmentId": "asgn-up-complete",
                                        "grantRevision": 1
                                    }
                                },
                                {
                                    "title": "Bare unlinked in progress",
                                    "status": "in_progress"
                                }
                            ]
                        }
                    }),
                ),
            );
            recs.insert(
                (
                    tofu_contracts::worker_assignment::NAMESPACE.into(),
                    format!("{owner}:asgn-up-complete"),
                ),
                (
                    1,
                    json!({
                        "owner": owner,
                        "assignment_id": "asgn-up-complete",
                        "parent_conversation_id": "coord-dep",
                        "project_path": dep_proj_str,
                        "status": "completed",
                        "review_status": "accepted"
                    }),
                ),
            );
            recs.insert(
                ("project.coordination.binding.v1".into(), code_bind_key),
                (1, json!({"user_id": owner, "projectPath": code_proj_str, "conversationId": "coord-code", "availability": "available"})),
            );
            recs.insert(
                ("project.coordinator.progress.v1".into(), code_board_key),
                (
                    1,
                    json!({"taskKeys": [], "board": {"revision": 1, "tasks": []}}),
                ),
            );
            recs.insert(
                (
                    tofu_contracts::worker_assignment::NAMESPACE.into(),
                    format!("{owner}:asgn-code-1"),
                ),
                (
                    1,
                    json!({
                        "owner": owner,
                        "assignment_id": "asgn-code-1",
                        "parent_conversation_id": "coord-code",
                        "project_path": code_proj_str,
                        "status": "completed",
                        "review_status": Value::Null
                    }),
                ),
            );
        }

        let attention = inspect_board_revival_attention(
            &routes,
            owner,
            &router_home.to_string_lossy(),
            &watchdog_home.to_string_lossy(),
            &HashSet::new(),
        )
        .await;
        let dep_item = attention
            .projects
            .iter()
            .find(|p| p.conversation_id == "coord-dep")
            .expect("coord-dep must be flagged");
        assert_eq!(dep_item.ready_to_dispatch, 1, "{dep_item:?}");
        assert_eq!(dep_item.unverified_in_progress, 1, "{dep_item:?}");

        let code_item = attention
            .projects
            .iter()
            .find(|p| p.conversation_id == "coord-code")
            .expect("coord-code must surface code_goal_gap");
        let code_gap = code_item.code_goal_gap.as_ref().expect("code_goal_gap");
        assert_eq!(
            code_gap.unreviewed_completed_workers,
            vec!["asgn-code-1".to_owned()]
        );
        assert!(
            code_gap
                .unlanded_integration_refs
                .iter()
                .any(|r| r.contains("refs/heads/tofu/integration/main")),
            "{code_gap:?}"
        );

        // 4. When watchdog_state_unchanged suppresses a repeat review of an actively
        //    stuck board, a durable `router.owner.attention.v1` record is emitted!
        *store.tasks.lock().unwrap() = vec![json!({
            "id": "system-19-router-watchdog-review",
            "user_id": owner,
            "system_key": "router-watchdog-review",
            "name": "Watchdog review",
            "schedule": "* * * * *",
            "task_type": "router_watchdog_review",
            "command": "Periodic Router Watchdog review",
            "enabled": true
        })];
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:12:00",
            1_796_897_520_000,
        )
        .await
        .unwrap();
        let _ = sweep_due_router_scheduler_tasks_at_settled(
            &routes,
            owner,
            port.clone(),
            "2026-12-10T10:13:00",
            1_796_897_580_000,
        )
        .await
        .unwrap();
        let owner_attn_ns = tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
        let stalled_records: Vec<Value> = store
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|((ns, _), _)| ns == owner_attn_ns)
            .map(|(_, (_, v))| v.clone())
            .collect();
        assert_eq!(
            stalled_records.len(),
            1,
            "watchdog_state_unchanged on stuck board must ensure durable owner attention record: {stalled_records:?}"
        );
        assert_eq!(
            stalled_records[0]["kind"],
            json!("coordinator_board_stalled")
        );
        assert_eq!(stalled_records[0]["status"], json!("open"));
    }
}
