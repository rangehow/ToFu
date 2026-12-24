//! Domain-organized tests for `project_dispatch_service`.

use super::*;
use tofu_project::dag_pump::{compile_dag_plan, NodeInputSpec};

/// Run one scheduler tick through the production spawn path, awaiting the
/// detached executions so tests can assert their durable outcomes. Returns
/// the number of occurrences that executed.
pub(super) async fn sweep_due_router_scheduler_tasks_at_settled(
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

pub(super) fn node(id: &str, wave: u32) -> DagTaskNode {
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

pub(super) fn snapshot_with(nodes: Vec<DagTaskNode>, dag_revision: u64) -> DispatchSnapshot {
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

pub(super) struct InMemoryDispatchStore {
    pub(super) docs: std::sync::Mutex<BTreeMap<(String, String, String), (i64, Value)>>,
    pub(super) tasks: std::sync::Mutex<Vec<Value>>,
    pub(super) conversations: std::sync::Mutex<BTreeMap<String, Value>>,
    pub(super) records: std::sync::Mutex<BTreeMap<(String, String), (i64, Value)>>,
    pub(super) active_jobs: std::sync::Mutex<Vec<Value>>,
    pub(super) commands: std::sync::Mutex<Vec<(String, Map<String, Value>)>>,
    pub(super) model_routing: std::sync::Mutex<Option<Value>>,
    pub(super) claim_refused: std::sync::atomic::AtomicBool,
    pub(super) fail_scheduler_writes: std::sync::atomic::AtomicBool,
    pub(super) fail_record_puts: std::sync::atomic::AtomicBool,
}

impl InMemoryDispatchStore {
    pub(super) fn new() -> Self {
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
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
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
pub(super) struct PendingBackupStore {
    pub(super) inner: Arc<InMemoryDispatchStore>,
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
                dyn std::future::Future<Output = Result<Value, crate::routes::RouteStorageError>>
                    + Send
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

pub(super) struct RecordingPort {
    pub(super) spawned: std::sync::Mutex<Vec<String>>,
    pub(super) wakes: std::sync::Mutex<Vec<(String, String, String)>>,
    pub(super) wake_error: Option<String>,
    pub(super) wake_outcome: std::sync::Mutex<CoordinatorWakeOutcome>,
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

pub(super) fn read_dispatch_lead_audit_records(logs_dir: &std::path::Path) -> Vec<Value> {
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

pub(super) fn attention_item(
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

pub(super) fn watchdog_notice_records(store: &InMemoryDispatchStore, owner: i64) -> Vec<Value> {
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

mod dag_and_coalescing;
mod goal_gap_tests;
mod scheduler_builtins_tests;
mod scheduler_claims_tests;
mod watchdog_review_tests;
