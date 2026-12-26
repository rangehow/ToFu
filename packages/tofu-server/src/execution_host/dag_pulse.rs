//! Non-blocking DAG worker-lease pulse sink over the dispatch storage authority.
//!
//! Responsibility: turn the harness's synchronous `tool_complete` hook into a
//! coalesced, asynchronous `task_nodes` heartbeat. The tool loop only sends on
//! an unbounded channel; one dedicated thread per worker drains pending pulses
//! and publishes at most one bounded document-CAS heartbeat per batch, so the model
//! turn never waits on storage and a burst of tool steps costs one commit.
//!
//! Entry points: [`DispatchLeasePulse::start`], [`plan_heartbeat`].
//!
//! Invariants: the state transition itself is owned by
//! `tofu_project::topology_tracker::record_worker_step_heartbeat`; this module
//! locates the exact node and checks the worker conversation id and publishes the versioned
//! document with the same bounded CAS contract the API host uses.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_core_rs::engine::tools::{DagPulseSink, ToolStepPulse};
use tofu_project::topology_tracker::{record_worker_step_heartbeat, DagTaskNode, TaskNodeState};
use tofu_storage_client::StorageV2Client;

use crate::execution_host::storage_fence::{
    FenceDecision, StorageReadinessFence, TransientFailureAction,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum PulseError {
    Storage { code: String, message: String },
    Other(String),
}

impl std::fmt::Display for PulseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PulseError::Storage { message, .. } | PulseError::Other(message) => {
                f.write_str(message)
            }
        }
    }
}

/// Same bound as the API-side CAS publisher.
const MAX_HEAD_CAS_RETRIES: usize = 8;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// One heartbeat to publish: the node document and the version it must fence.
#[derive(Debug, Clone, PartialEq)]
pub struct HeartbeatPlan {
    pub node_id: String,
    pub expected_version: i64,
    pub node: DagTaskNode,
}

/// Pure planning half of the heartbeat: find the node whose running worker is
/// this conversation and apply the step transition. Returns `Ok(None)` when the
/// worker is not bound to a node yet (normal during admission), which the sink
/// treats as "retry on the next pulse".
pub fn plan_heartbeat(
    documents: &[(String, i64, Value)],
    conversation_id: &str,
    tool_name: Option<String>,
    touched_files_delta: u32,
    now_ms: i64,
) -> Result<Option<HeartbeatPlan>, String> {
    for (node_id, version, raw) in documents {
        let node: DagTaskNode = serde_json::from_value(raw.clone())
            .map_err(|error| format!("invalid task node {node_id}: {error}"))?;
        let TaskNodeState::Running { worker_conv_id, .. } = &node.state else {
            continue;
        };
        if worker_conv_id != conversation_id {
            continue;
        }
        let mut nodes: BTreeMap<String, DagTaskNode> = BTreeMap::new();
        nodes.insert(node.node_id.clone(), node);
        record_worker_step_heartbeat(&mut nodes, node_id, tool_name, touched_files_delta, now_ms)?;
        let node = nodes.remove(node_id).expect("node exists");
        return Ok(Some(HeartbeatPlan {
            node_id: node_id.clone(),
            expected_version: *version,
            node,
        }));
    }
    Ok(None)
}

fn payload(owner: i64, project_path: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(
        "project_path".to_owned(),
        Value::String(project_path.to_owned()),
    );
    payload
}

fn read_node(
    client: &StorageV2Client,
    owner: i64,
    project_path: &str,
    id: &str,
) -> Result<Option<(i64, Value)>, PulseError> {
    let mut query = payload(owner, project_path);
    query.insert(
        "collection".to_owned(),
        Value::String("task_nodes".to_owned()),
    );
    query.insert("id".to_owned(), Value::String(id.to_owned()));
    let raw = client
        .query("project.dispatch.get", Some(&query), None, None)
        .map_err(|error| PulseError::Storage {
            code: error.code,
            message: format!("get task node {id}: {}", error.message),
        })?;
    if raw.is_null() {
        return Ok(None);
    }
    Ok(Some((
        raw.get("version").and_then(Value::as_i64).unwrap_or(0),
        raw.get("value").cloned().unwrap_or(Value::Null),
    )))
}

fn is_file_write_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "write_file"
            | "edit_file"
            | "multi_edit"
            | "delete_file"
            | "move_file"
            | "apply_patch"
            | "create_file"
            | "patch_file"
    )
}

/// Compute the touched-files delta for one tool step pulse.
pub(crate) fn touched_files_delta_for_pulse(pulse: &ToolStepPulse) -> u32 {
    u32::from(!pulse.is_error && is_file_write_tool(&pulse.tool_name))
}

/// Publish one heartbeat. `Ok(false)` means no bound running node was found.
fn heartbeat_once(
    client: &StorageV2Client,
    owner: i64,
    project_path: &str,
    node_id: &str,
    conversation_id: &str,
    tool_name: Option<String>,
    touched_files_delta: u32,
    now_ms: i64,
) -> Result<bool, PulseError> {
    for attempt in 1..=MAX_HEAD_CAS_RETRIES {
        let Some((version, value)) = read_node(client, owner, project_path, node_id)? else {
            return Ok(false);
        };
        let documents = [(node_id.to_owned(), version, value)];
        let Some(plan) = plan_heartbeat(
            &documents,
            conversation_id,
            tool_name.clone(),
            touched_files_delta,
            now_ms,
        )
        .map_err(PulseError::Other)?
        else {
            return Ok(false);
        };

        let mut commit = payload(owner, project_path);
        commit.insert(
            "changes".to_owned(),
            json!([{
                "collection": "task_nodes",
                "id": plan.node_id,
                "expected_version": plan.expected_version,
                "value": serde_json::to_value(&plan.node)
                    .map_err(|error| PulseError::Other(format!("serialize node: {error}")))?,
            }]),
        );
        match client.command("project.dispatch.commit", Some(&commit), None, None) {
            Ok(_) => return Ok(true),
            Err(error) if error.code == "database_conflict" && attempt < MAX_HEAD_CAS_RETRIES => {
                std::thread::sleep(std::time::Duration::from_millis(3 * attempt as u64));
            }
            Err(error) if error.code == "database_conflict" => {
                return Err(PulseError::Other(
                    "lease heartbeat CAS did not converge".to_owned(),
                ));
            }
            Err(error) => {
                return Err(PulseError::Storage {
                    code: error.code,
                    message: format!("lease heartbeat commit: {}", error.message),
                });
            }
        }
    }
    Ok(false)
}

/// Per-worker pulse sink. Sending is non-blocking; one dedicated thread drains
/// the channel and publishes at most one heartbeat per batch of tool steps.
pub struct DispatchLeasePulse {
    tx: Option<Sender<(String, u32)>>,
    conversation_id: String,
}

impl DispatchLeasePulse {
    pub fn start(
        client: Arc<StorageV2Client>,
        owner_user_id: i64,
        project_path: String,
        node_id: String,
        conversation_id: String,
    ) -> Arc<Self> {
        Self::start_with_fence(
            client,
            owner_user_id,
            project_path,
            node_id,
            conversation_id,
            StorageReadinessFence::shared(),
        )
    }

    pub fn start_with_fence(
        client: Arc<StorageV2Client>,
        owner_user_id: i64,
        project_path: String,
        node_id: String,
        conversation_id: String,
        storage_fence: Arc<StorageReadinessFence>,
    ) -> Arc<Self> {
        let (tx, rx): (Sender<(String, u32)>, Receiver<(String, u32)>) = mpsc::channel();
        let thread_conversation = conversation_id.clone();
        let tx = match std::thread::Builder::new()
            .name("tofu-dag-lease".to_owned())
            .spawn(move || {
                drain_pulses(
                    rx,
                    client,
                    owner_user_id,
                    project_path,
                    node_id,
                    thread_conversation,
                    storage_fence,
                )
            }) {
            Ok(_) => Some(tx),
            Err(error) => {
                eprintln!(
                    "tofu-server execution_host: failed to spawn DAG lease pulse thread: {error}"
                );
                None
            }
        };
        Arc::new(Self {
            tx,
            conversation_id,
        })
    }

    /// Publish one heartbeat synchronously. Used by tests and by compositions
    /// that already own an off-turn thread.
    pub fn heartbeat_now(
        client: &StorageV2Client,
        owner_user_id: i64,
        project_path: &str,
        node_id: &str,
        conversation_id: &str,
        tool_name: Option<String>,
    ) -> Result<bool, String> {
        let delta = u32::from(tool_name.as_deref().is_some_and(is_file_write_tool));
        heartbeat_once(
            client,
            owner_user_id,
            project_path,
            node_id,
            conversation_id,
            tool_name,
            delta,
            now_ms(),
        )
        .map_err(|error| error.to_string())
    }
}

fn drain_pulses(
    rx: Receiver<(String, u32)>,
    client: Arc<StorageV2Client>,
    owner_user_id: i64,
    project_path: String,
    node_id: String,
    conversation_id: String,
    fence: Arc<StorageReadinessFence>,
) {
    drain_pulses_with(
        rx,
        &fence,
        |tool, delta| {
            heartbeat_once(
                &client,
                owner_user_id,
                &project_path,
                &node_id,
                &conversation_id,
                Some(tool.to_owned()),
                delta,
                now_ms(),
            )
            .map(|_| ())
        },
        |msg| eprintln!("{msg}"),
    );
}

fn drain_pulses_with<Publish, Log>(
    rx: Receiver<(String, u32)>,
    fence: &StorageReadinessFence,
    mut publish: Publish,
    mut log: Log,
) where
    Publish: FnMut(&str, u32) -> Result<(), PulseError>,
    Log: FnMut(&str),
{
    while let Ok((first_tool, first_delta)) = rx.recv() {
        // Coalesce a burst: keep the last tool name and sum the touched-file
        // deltas across every pulse in the batch so no file edit is lost.
        let mut last = first_tool;
        let mut total_delta = first_delta;
        let mut reconnect_attempt: u32 = 0;
        loop {
            if fence.wait_until_ready_or_probe(reconnect_attempt) == FenceDecision::Draining {
                return;
            }
            // Drain any additional pulses that arrived before or while parked
            // on the readiness fence so recovery emits one coalesced commit.
            while let Ok((next_tool, next_delta)) = rx.try_recv() {
                last = next_tool;
                total_delta = total_delta.saturating_add(next_delta);
            }
            match publish(&last, total_delta) {
                Ok(()) => {
                    fence.mark_ready();
                    break;
                }
                Err(PulseError::Storage { code, message }) => {
                    match fence.report_transient_failure(&code, &message) {
                        Some(TransientFailureAction::LogOnceAndWait { generation }) => {
                            reconnect_attempt = reconnect_attempt.saturating_add(1);
                            log(&format!(
                                "tofu-server execution_host: storage unavailable during DAG lease pulse \
                                 (reconnect window {generation}); suspending until ready: {message}"
                            ));
                        }
                        Some(TransientFailureAction::WaitSilently { .. }) => {
                            reconnect_attempt = reconnect_attempt.saturating_add(1);
                        }
                        Some(TransientFailureAction::Draining) => return,
                        None => {
                            fence.release_reconnect_probe();
                            log(&format!(
                                "tofu-server execution_host: DAG lease pulse failed: {message}"
                            ));
                            break;
                        }
                    }
                }
                Err(PulseError::Other(message)) => {
                    fence.release_reconnect_probe();
                    log(&format!(
                        "tofu-server execution_host: DAG lease pulse failed: {message}"
                    ));
                    break;
                }
            }
        }
    }
}

impl DagPulseSink for DispatchLeasePulse {
    fn record_tool_step(&self, pulse: &ToolStepPulse) {
        if pulse.conversation_id != self.conversation_id {
            return;
        }
        if let Some(tx) = &self.tx {
            // Unbounded send: dropping a pulse would be worse than queueing it, and
            // the drain thread coalesces bursts into one commit.
            let delta = touched_files_delta_for_pulse(pulse);
            let _ = tx.send((pulse.tool_name.clone(), delta));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running_node(id: &str, conv: &str) -> DagTaskNode {
        DagTaskNode {
            node_id: id.into(),
            dag_revision: 1,
            spec_fingerprint: "fp".into(),
            source_directive_id: Some("dir:1".into()),
            title: id.into(),
            prompt_spec: "p".into(),
            depends_on: vec![],
            unmet_deps_count: 0,
            wave_index: 0,
            critical_path_weight: 0,
            read_scopes: vec![],
            write_scopes: vec!["src".into()],
            model: None,
            allow_repo_wide_write: false,
            allow_barrier_dep: false,
            acceptance_checks: vec![],
            resolved_decision_notes: vec![],
            max_retries: 1,
            retry_count: 0,
            state: TaskNodeState::Running {
                worker_conv_id: conv.into(),
                attempt_id: "attempt".into(),
                isolation: tofu_project::write_lease_arbiter::WriteIsolationMode::ReadOnly,
                started_at_ms: 1_000,
                lease_expires_at_ms: 181_000,
                step_count: 3,
                last_tool_name: Some("read_file".into()),
                touched_files_count: 1,
                last_progress_at_ms: 1_000,
                progress_units: 3,
            },
        }
    }

    #[test]
    fn plan_finds_the_worker_node_and_advances_the_lease() {
        let value = serde_json::to_value(running_node("n1", "conv-1")).unwrap();
        let documents = vec![
            (
                "n0".to_string(),
                1,
                serde_json::to_value(running_node("n0", "conv-other")).unwrap(),
            ),
            ("n1".to_string(), 4, value),
        ];
        let plan = plan_heartbeat(&documents, "conv-1", Some("write_file".into()), 2, 300_000)
            .unwrap()
            .expect("bound worker");
        assert_eq!(plan.node_id, "n1");
        assert_eq!(plan.expected_version, 4);
        match plan.node.state {
            TaskNodeState::Running {
                lease_expires_at_ms,
                step_count,
                last_tool_name,
                touched_files_count,
                ..
            } => {
                assert_eq!(lease_expires_at_ms, 300_000 + 180_000);
                assert_eq!(step_count, 4);
                assert_eq!(last_tool_name.as_deref(), Some("write_file"));
                assert_eq!(touched_files_count, 3);
            }
            other => panic!("expected running, got {other:?}"),
        }
    }

    #[test]
    fn plan_ignores_unbound_or_terminal_nodes() {
        let mut terminal = running_node("n2", "conv-1");
        terminal.state = TaskNodeState::Succeeded {
            worker_conv_id: "conv-1".into(),
            landed_sha: None,
            completed_at_ms: 5,
            note: None,
        };
        let documents = vec![("n2".to_string(), 1, serde_json::to_value(terminal).unwrap())];
        assert!(plan_heartbeat(&documents, "conv-1", None, 0, 400_000)
            .unwrap()
            .is_none());
        let documents = vec![(
            "n1".to_string(),
            1,
            serde_json::to_value(running_node("n1", "conv-1")).unwrap(),
        )];
        assert!(plan_heartbeat(&documents, "conv-2", None, 0, 400_000)
            .unwrap()
            .is_none());
    }

    #[test]
    fn plan_rejects_a_corrupt_node_document() {
        let documents = vec![("bad".to_string(), 1, json!({"nodeId": "bad"}))];
        assert!(plan_heartbeat(&documents, "conv-1", None, 0, 1).is_err());
    }

    #[test]
    fn touched_files_delta_counts_successful_writes_and_ignores_reads_and_errors() {
        let pulse = |tool: &str, is_error: bool| ToolStepPulse {
            owner_user_id: 7,
            task_id: "t-1".into(),
            conversation_id: "conv-1".into(),
            tool_name: tool.into(),
            is_error,
        };
        assert_eq!(
            touched_files_delta_for_pulse(&pulse("write_file", false)),
            1
        );
        assert_eq!(touched_files_delta_for_pulse(&pulse("edit_file", false)), 1);
        assert_eq!(
            touched_files_delta_for_pulse(&pulse("apply_patch", false)),
            1
        );
        assert_eq!(touched_files_delta_for_pulse(&pulse("write_file", true)), 0);
        assert_eq!(touched_files_delta_for_pulse(&pulse("read_file", false)), 0);
        assert_eq!(
            touched_files_delta_for_pulse(&pulse("grep_search", false)),
            0
        );
    }

    #[test]
    fn drain_pulses_suspends_during_storage_restart_and_coalesces_until_ready() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Mutex;

        let fence = StorageReadinessFence::shared();
        let (tx, rx) = mpsc::channel();
        let storage_down = Arc::new(AtomicBool::new(true));
        let delivered = Arc::new(Mutex::new(Vec::<(String, u32)>::new()));
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));

        let f_worker = Arc::clone(&fence);
        let down_worker = Arc::clone(&storage_down);
        let del_worker = Arc::clone(&delivered);
        let logs_worker = Arc::clone(&logs);
        let worker = std::thread::spawn(move || {
            drain_pulses_with(
                rx,
                &f_worker,
                |tool, delta| {
                    if down_worker.load(Ordering::SeqCst) {
                        Err(PulseError::Storage {
                            code: "database_unavailable".to_owned(),
                            message: "storage.v2 transport closed before dispatch".to_owned(),
                        })
                    } else {
                        del_worker.lock().unwrap().push((tool.to_owned(), delta));
                        Ok(())
                    }
                },
                |msg| logs_worker.lock().unwrap().push(msg.to_owned()),
            );
        });

        tx.send(("edit_file".to_owned(), 1)).unwrap();
        while !matches!(
            fence.state(),
            crate::execution_host::storage_fence::StorageReadinessState::Reconnecting { .. }
        ) {
            std::thread::yield_now();
        }
        // Additional tool pulses during outage coalesce without spinning or logging.
        tx.send(("write_file".to_owned(), 1)).unwrap();
        tx.send(("apply_patch".to_owned(), 1)).unwrap();

        storage_down.store(false, Ordering::SeqCst);
        fence.mark_ready();
        drop(tx);
        worker.join().unwrap();

        assert_eq!(
            *delivered.lock().unwrap(),
            vec![("apply_patch".to_owned(), 3)],
            "pulses queued during outage must coalesce into one commit on recovery"
        );
        assert_eq!(
            logs.lock().unwrap().len(),
            1,
            "storage restart outage must emit exactly one transition log"
        );
    }

    #[test]
    fn drain_pulses_exits_quietly_when_fence_drains() {
        use std::sync::Mutex;

        let fence = StorageReadinessFence::shared();
        fence.begin_drain("planned_shutdown");
        let (tx, rx) = mpsc::channel();
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));

        let f_worker = Arc::clone(&fence);
        let logs_worker = Arc::clone(&logs);
        let worker = std::thread::spawn(move || {
            drain_pulses_with(
                rx,
                &f_worker,
                |_, _| panic!("must not call storage while draining"),
                |msg| logs_worker.lock().unwrap().push(msg.to_owned()),
            );
        });

        tx.send(("write_file".to_owned(), 1)).unwrap();
        worker.join().unwrap();
        assert!(logs.lock().unwrap().is_empty());
    }
}
