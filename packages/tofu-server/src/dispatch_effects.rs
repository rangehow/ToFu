#![forbid(unsafe_code)]
//! The resident-execution owner's implementation of the DAG effect port.
//!
//! Responsibility: turn a committed dispatch transition's spawn/abort commands
//! into real L2 sessions in `execution_host`. Spawns are idempotent on the
//! transition's `spawn_idempotency_key` (the task id and attempt id are derived
//! from it, and the host dedupes that pair); aborts resolve the worker by its
//! conversation id so the DAG's stored identity is enough.
//!
//! The port never runs before the dispatch head CAS won: `project_dispatch_service`
//! calls it only after `project.dispatch.commit` returned Ok.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::execution_host::engine::{CommandControlClient, ControlEndpoint};
use crate::execution_host::{
    ExecutionHostPort, Message, NativeExecutionHost, Role, StartRequest, SteerRequest, TaskIdentity,
};
use serde_json::{json, Map, Value};
use tofu_core_rs::engine::tools::{FileEditGuard, FileEditMutex};
use tofu_front_host::project_dispatch_service::{
    CoordinatorWakeOutcome, DispatchEffectPort, VerificationOutcome, VerifyNodeCommand,
    WorkerProbe, WorkerProgress,
};
use tofu_project::dag_pump::{AbortWorkerCommand, SpawnWorkerCommand};
use tofu_project::topology_tracker::DEFAULT_WORKER_LEASE_TTL_MS;
use tofu_project::write_lease_arbiter::WriteIsolationMode;
use tofu_storage_client::StorageV2Client;

const WORKER_CHECKPOINT_NAMESPACE: &str = "dag.worker_checkpoint.v1";
/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
pub(crate) const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

use tofu_bytes_util::sha256_hex;

pub(crate) fn content_addressed_command_id(
    operation: &str,
    owner_user_id: i64,
    candidate_prefix: &str,
    fallback_prefix: &str,
    payload: Value,
) -> (Value, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert("operation".to_owned(), Value::String(operation.to_owned()));
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("payload".to_owned(), payload);
    let mut envelope = Value::Object(envelope);
    envelope.sort_all_objects();
    let digest = sha256_hex(&serde_json::to_vec(&envelope).unwrap_or_default());
    let payload_out = match envelope {
        Value::Object(mut map) => map.remove("payload").unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let candidate = format!("{candidate_prefix}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("{fallback_prefix}:{digest}")
    };
    (payload_out, cmd_id)
}

fn dag_abort_cancel_command_id(
    owner: i64,
    task_id: &str,
    now_ms: i64,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("dag-abort-cancel:{owner}:{task_id}:{now_ms}");
    let fallback_prefix = format!("dag-abort-cancel:{owner}:{now_ms}");
    content_addressed_command_id(
        "worker_job.request_cancel",
        owner,
        &candidate_prefix,
        &fallback_prefix,
        payload,
    )
}

fn worker_checkpoint_put_command_id(
    owner: i64,
    conversation: &str,
    turn_id: &str,
    existing_ver: u64,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("dag-ckpt:{conversation}:{turn_id}:{existing_ver}");
    let fallback_prefix = format!("dag-ckpt:{owner}:{existing_ver}");
    content_addressed_command_id(
        "record.put",
        owner,
        &candidate_prefix,
        &fallback_prefix,
        payload,
    )
}

fn worker_checkpoint_projection_command_id(
    owner: i64,
    turn_id: &str,
    rev: u64,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("dag-ckpt-proj:{turn_id}:{rev}");
    let fallback_prefix = format!("dag-ckpt-proj:{owner}:{rev}");
    content_addressed_command_id(
        "turn.projection.update",
        owner,
        &candidate_prefix,
        &fallback_prefix,
        payload,
    )
}

fn wake_steer_command_id(key: &str) -> String {
    format!("wake-steer:{}", &sha256_hex(key.as_bytes())[..24])
}

fn is_valid_git_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_git_ancestor(project: &std::path::Path, ancestor: &str, descendant: &str) -> bool {
    let Some(top) = project.to_str() else {
        return false;
    };
    tofu_project::git_landing_engine::bl_fast_forward_check_rust(
        top,
        ancestor,
        descendant,
        "",
        &HashMap::new(),
    )
    .is_ok_and(|receipt| receipt["status"].as_str() == Some("ff"))
}

fn git_branch_exists(project: &std::path::Path, branch: &str) -> bool {
    !tofu_project::git_lanes_engine::branch_tip(project, branch, &HashMap::new()).is_empty()
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub struct PreparedDispatchTurn {
    turn_id: String,
    attempt_id: String,
    base_revision: u64,
    terminal: bool,
}

/// Delivery outcome of a busy coordinator conversation (`turn_in_progress`):
/// a committed steer to the active attempt, a retried dispatch Turn that
/// materialized after all, or a durable queue entry.
pub enum BusyWakeOutcome {
    Steered(String),
    Dispatched,
    Queued,
}

pub struct DispatchTurn<'a> {
    pub owner: i64,
    pub conversation: &'a str,
    pub task: &'a str,
    pub prompt: &'a str,
    pub config: &'a Value,
}

/// Materializes the worker conversation row before the session starts. Split
/// from the effect port so a composition (and a test) can provide the storage
/// authority without the port owning its wire client.
pub trait WorkerConversationPort: Send + Sync {
    fn ensure_worker_conversation(
        &self,
        owner_user_id: i64,
        project_path: &str,
        conversation_id: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<(), String>;

    fn durable_worker_probe(
        &self,
        _owner: i64,
        _conversation: &str,
    ) -> Result<WorkerProbe, String> {
        Ok(WorkerProbe::Unknown)
    }

    /// Read-only monotonic assistant output counter from durable turn state
    /// (`projectionRevision` for the active turn), used in split-process mode
    /// where `tofu-engine serve` owns live streaming turns.
    fn durable_worker_progress(
        &self,
        _owner: i64,
        _conversation: &str,
        _turn_id: Option<&str>,
    ) -> Option<u64> {
        None
    }

    fn coordinator_model(&self, _owner: i64, _conversation: &str) -> Result<String, String> {
        Err("Project coordinator model unavailable".into())
    }

    fn fallback_model(&self, _owner: i64, _conversation: &str) -> Option<String> {
        None
    }

    fn coordinator_models(
        &self,
        owner: i64,
        conversation: &str,
    ) -> Result<(String, Option<String>), String> {
        let model = self.coordinator_model(owner, conversation)?;
        let fallback = self.fallback_model(owner, conversation);
        Ok((model, fallback))
    }

    fn prepare_turn(&self, turn: DispatchTurn<'_>) -> Result<PreparedDispatchTurn, String> {
        Ok(PreparedDispatchTurn {
            turn_id: turn.task.to_owned(),
            attempt_id: turn.task.to_owned(),
            base_revision: 0,
            terminal: false,
        })
    }

    /// Materialize and enqueue a durable worker-dispatched `virtual_user` Turn
    /// (`dispatch_worker: true, dispatch_mode: "conversation_executor"`) so
    /// `tofu-engine serve` executes it with full MCP/search/browser/live-stream
    /// visibility and restart resilience.
    fn dispatch_worker_turn(&self, turn: DispatchTurn<'_>) -> Result<PreparedDispatchTurn, String> {
        self.prepare_turn(turn)
    }

    /// When a target Coordinator/Router is busy (`turn_in_progress`), commit a
    /// live steer (`turn.steer.commit`), retry the dispatch Turn, or fall back
    /// cleanly to `queue.enqueue` instead of failing forever.
    fn steer_or_enqueue_busy_conversation(
        &self,
        _owner: i64,
        _conversation: &str,
        _key: &str,
        _brief: &str,
        _config: &Value,
    ) -> Result<BusyWakeOutcome, String> {
        Err("Busy conversation steer/queue fallback unavailable".into())
    }

    /// Cancel all active durable worker jobs (`conversation-attempt`,
    /// `conversation-plan`) bound to `conversation`, returning cancelled task IDs.
    fn cancel_conversation_worker_jobs(
        &self,
        _owner: i64,
        _conversation: &str,
        _reason: &str,
    ) -> Vec<String> {
        Vec::new()
    }

    /// Reconstruct prior conversation history for embedded coordinator/router
    /// wakes across TofuDB, SQLite, and Postgres.
    fn load_history_messages(
        &self,
        _owner: i64,
        _conversation: &str,
        _turn_id: &str,
        _config: &Map<String, Value>,
    ) -> Vec<Message> {
        Vec::new()
    }

    /// Resolve the recorded git lane branch for a worker conversation, if any.
    fn worker_lane_branch(&self, _owner: i64, _conversation: &str) -> Option<String> {
        None
    }

    /// Persist a worker's scoped checkpoint receipt durably (projection +
    /// `dag.worker_checkpoint.v1`) so restart probes never lose `checkpointSha`.
    fn persist_worker_checkpoint(
        &self,
        _owner: i64,
        _conversation: &str,
        _turn_id: &str,
        _checkpoint_sha: Option<&str>,
        _error: Option<&str>,
    ) {
    }
}

/// Production conversation materializer over the shared storage authority.
pub struct StorageWorkerConversations {
    client: Arc<StorageV2Client>,
}

impl StorageWorkerConversations {
    pub fn new(client: Arc<StorageV2Client>) -> Self {
        Self { client }
    }
}

impl WorkerConversationPort for StorageWorkerConversations {
    fn ensure_worker_conversation(
        &self,
        owner_user_id: i64,
        project_path: &str,
        conversation_id: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<(), String> {
        let storage = &self.client;
        let mut get = Map::new();
        get.insert(
            "conv_id".to_owned(),
            Value::String(conversation_id.to_owned()),
        );
        get.insert("user_id".to_owned(), Value::from(owner_user_id));
        get.insert("derive_messages".to_owned(), Value::Bool(false));
        let existing = storage
            .query("conversation.get", Some(&get), None, None)
            .map_err(|error| format!("read worker conversation: {}", error.message))?;
        if !existing.is_null() {
            return Ok(());
        }
        let mut create = Map::new();
        create.insert(
            "conv_id".to_owned(),
            Value::String(conversation_id.to_owned()),
        );
        create.insert("user_id".to_owned(), Value::from(owner_user_id));
        create.insert(
            "title".to_owned(),
            Value::String(format!("DAG worker {}", command.node_id)),
        );
        let isolation_label = match &command.isolation {
            WriteIsolationMode::ReadOnly => "read_only",
            WriteIsolationMode::SharedCheckoutDisjoint => "shared_checkout_disjoint",
            WriteIsolationMode::IsolatedTaskWorktree { .. } => "isolated_task_worktree",
        };
        let lane_branch = match &command.isolation {
            WriteIsolationMode::IsolatedTaskWorktree { lane_branch }
                if !lane_branch.trim().is_empty() =>
            {
                Some(lane_branch.trim().to_owned())
            }
            _ => None,
        };
        // A DAG Worker belongs to the project's bound Coordinator. The sidebar
        // groups Coordinator-started conversations by the server-issued
        // `_coordinatorSource`, so resolve the binding when the row is
        // materialized instead of leaving a dispatched Worker ungrouped.
        let mut settings = json!({
            "projectPath": project_path,
            "dagNodeId": command.node_id,
            "dagRevision": command.dag_revision,
            "writeScopes": command.write_scopes,
            "readScopes": command.read_scopes,
            "dagIsolation": isolation_label,
            "dagLaneBranch": lane_branch,
        });
        let normalized_project = tofu_bytes_util::normalize_project_path(project_path);
        if !normalized_project.is_empty() {
            let mut binding_query = Map::new();
            binding_query.insert("user_id".to_owned(), Value::from(owner_user_id));
            binding_query.insert(
                "namespace".to_owned(),
                Value::String(
                    tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE.to_owned(),
                ),
            );
            binding_query.insert(
                "key".to_owned(),
                Value::String(format!(
                    "{owner_user_id}:{}",
                    sha256_hex(normalized_project.as_bytes())
                )),
            );
            if let Ok(record) = storage.query("record.get", Some(&binding_query), None, None) {
                if let Some(coordinator) = record
                    .pointer("/value/conversationId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty() && id.chars().count() <= 256)
                {
                    settings["_coordinatorSource"] = Value::String(coordinator.to_owned());
                }
            }
        }
        create.insert("settings".to_owned(), settings);
        storage
            .command(
                "conversation.create",
                Some(&create),
                Some(&format!(
                    "dag-worker-conv-{}",
                    command.spawn_idempotency_key
                )),
                None,
            )
            .map_err(|error| format!("create worker conversation: {}", error.message))?;
        Ok(())
    }

    fn durable_worker_probe(&self, owner: i64, conversation: &str) -> Result<WorkerProbe, String> {
        // Check active durable worker jobs first so split-process workers
        // executing inside `tofu-engine serve` report Active accurately.
        if let Ok(Value::Array(jobs)) = self.client.query(
            "worker_job.active.list",
            json!({
                "user_id": owner,
                "task_kinds": ["conversation-attempt", "conversation-plan"],
            })
            .as_object(),
            None,
            None,
        ) {
            let active = jobs.iter().any(|row| {
                row.get("conversationId")
                    .or_else(|| row.get("convId"))
                    .or_else(|| row.pointer("/payload/conversationId"))
                    .and_then(Value::as_str)
                    == Some(conversation)
            });
            if active {
                return Ok(WorkerProbe::Active);
            }
        }
        let result = self
            .client
            .query(
                "turn.sync.snapshot",
                json!({
                    "conversation_id": conversation,
                    "user_id": owner,
                    "turn_limit": 1,
                })
                .as_object(),
                None,
                None,
            )
            .map_err(|error| error.message)?;
        let turn = result
            .get("turns")
            .and_then(Value::as_array)
            .and_then(|turns| {
                turns
                    .iter()
                    .rev()
                    .find(|t| t.get("laneId").and_then(Value::as_str).unwrap_or("main") == "main")
            })
            .unwrap_or(&Value::Null);
        let mut checkpoint_sha = turn
            .pointer("/projection/checkpointSha")
            .or_else(|| turn.pointer("/metadata/checkpointSha"))
            .and_then(Value::as_str)
            .filter(|sha| is_valid_git_sha(sha))
            .map(str::to_owned);
        let mut checkpoint_error: Option<String> = None;
        if checkpoint_sha.is_none() {
            if let Ok(rec) = self.client.query(
                "record.get",
                json!({
                    "namespace": WORKER_CHECKPOINT_NAMESPACE,
                    "user_id": owner,
                    "key": format!("u{owner}:{conversation}"),
                })
                .as_object(),
                None,
                None,
            ) {
                if let Some(val) = rec.get("value") {
                    checkpoint_sha = val
                        .get("checkpointSha")
                        .and_then(Value::as_str)
                        .filter(|sha| is_valid_git_sha(sha))
                        .map(str::to_owned);
                    if checkpoint_sha.is_none() {
                        checkpoint_error = val
                            .get("checkpointError")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                    }
                }
            }
        }
        if checkpoint_sha.is_none()
            && checkpoint_error.is_none()
            && turn["status"].as_str() == Some("completed")
        {
            // Last-resort restart recovery: inspect the worker's recorded
            // attempt config / worktree HEAD so restarts never falsely fail a
            // writable worker that committed its checkpoint before process exit.
            checkpoint_sha = self.recover_checkpoint_from_worktree(owner, conversation, turn);
        }
        match turn["status"].as_str() {
            Some("completed") => {
                if let Some(err) = checkpoint_error {
                    Ok(WorkerProbe::Settled {
                        success: false,
                        detail: err,
                        checkpoint_sha: None,
                    })
                } else {
                    Ok(WorkerProbe::Settled {
                        success: true,
                        detail: String::new(),
                        checkpoint_sha,
                    })
                }
            }
            Some("failed" | "interrupted" | "truncated" | "cancelled") => {
                Ok(WorkerProbe::Settled {
                    success: false,
                    detail: turn["status"].as_str().unwrap_or_default().into(),
                    checkpoint_sha,
                })
            }
            _ => Ok(WorkerProbe::Unknown),
        }
    }

    fn durable_worker_progress(
        &self,
        owner: i64,
        conversation: &str,
        turn_id: Option<&str>,
    ) -> Option<u64> {
        if let Some(tid) = turn_id.filter(|id| !id.trim().is_empty()) {
            let turn = self
                .client
                .query(
                    "turn.get",
                    json!({
                        "user_id": owner,
                        "conversation_id": conversation,
                        "turn_id": tid,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .ok()?;
            return turn.get("projectionRevision").and_then(Value::as_u64);
        }
        let snapshot = self
            .client
            .query(
                "turn.sync.snapshot",
                json!({
                    "conversation_id": conversation,
                    "user_id": owner,
                    "turn_limit": 1,
                })
                .as_object(),
                None,
                None,
            )
            .ok()?;
        snapshot
            .get("turns")
            .and_then(Value::as_array)
            .and_then(|turns| {
                turns
                    .iter()
                    .rev()
                    .find(|t| t.get("laneId").and_then(Value::as_str).unwrap_or("main") == "main")
            })
            .and_then(|turn| turn.get("projectionRevision").and_then(Value::as_u64))
    }

    fn fallback_model(&self, owner: i64, conversation: &str) -> Option<String> {
        let data = self
            .client
            .query(
                "conversation.get",
                json!({"user_id": owner, "conv_id": conversation, "derive_messages": false})
                    .as_object(),
                None,
                None,
            )
            .ok()?;
        data.pointer("/settings/fallbackModel")
            .or_else(|| data.pointer("/metadata/settings/fallbackModel"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
    }

    fn coordinator_model(&self, owner: i64, conversation: &str) -> Result<String, String> {
        self.coordinator_models(owner, conversation)
            .map(|(model, _)| model)
    }

    fn coordinator_models(
        &self,
        owner: i64,
        conversation: &str,
    ) -> Result<(String, Option<String>), String> {
        let data = self
            .client
            .query(
                "conversation.get",
                json!({"user_id": owner, "conv_id": conversation, "derive_messages": false})
                    .as_object(),
                None,
                None,
            )
            .map_err(|error| error.message)?;
        let model = data
            .pointer("/settings/model")
            .or_else(|| data.pointer("/metadata/settings/model"))
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "Project coordinator has no selected model".to_owned())?;
        let fallback = data
            .pointer("/settings/fallbackModel")
            .or_else(|| data.pointer("/metadata/settings/fallbackModel"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        Ok((model, fallback))
    }

    fn prepare_turn(&self, turn: DispatchTurn<'_>) -> Result<PreparedDispatchTurn, String> {
        let DispatchTurn {
            owner,
            conversation,
            task,
            prompt,
            config,
        } = turn;
        let pair = self
            .client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": conversation,
                    "user_id": owner,
                    "command_id": task,
                    "input_actor": "virtual_user",
                    "input_projection": {"content": prompt},
                    "config": config,
                    "require_lane_idle": true,
                })
                .as_object(),
                Some(task),
                None,
            )
            .map_err(|error| {
                format!(
                    "materialize dispatch Turn: {}: {}",
                    error.code, error.message
                )
            })?;
        let attempt = &pair["attempt"];
        let turn_id = attempt["turnId"]
            .as_str()
            .ok_or("missing dispatch Turn id")?;
        let attempt_id = attempt["attemptId"]
            .as_str()
            .ok_or("missing dispatch attempt id")?;
        let bound = self
            .client
            .command(
                "turn.attempt.bind",
                json!({"user_id":owner,"attempt_id":attempt_id,"task_id":task}).as_object(),
                Some(&format!("{task}:bind")),
                None,
            )
            .map_err(|error| format!("bind dispatch attempt: {}: {}", error.code, error.message))?;
        let current = self
            .client
            .query(
                "turn.get",
                json!({"user_id": owner, "conversation_id": conversation, "turn_id": turn_id})
                    .as_object(),
                None,
                None,
            )
            .map_err(|error| format!("read dispatch Turn: {}", error.message))?;
        let terminal = matches!(
            current["status"].as_str(),
            Some("completed" | "failed" | "interrupted" | "truncated" | "superseded" | "cancelled")
        );
        if !terminal && bound["taskId"] != task {
            return Err("Dispatch attempt is not bound to the committed task".into());
        }
        let base_revision = current["projectionRevision"]
            .as_u64()
            .ok_or("Missing dispatch Turn projection revision")?;
        Ok(PreparedDispatchTurn {
            turn_id: turn_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            base_revision,
            terminal,
        })
    }

    fn dispatch_worker_turn(&self, turn: DispatchTurn<'_>) -> Result<PreparedDispatchTurn, String> {
        let DispatchTurn {
            owner,
            conversation,
            task,
            prompt,
            config,
        } = turn;
        let pair = self
            .client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": conversation,
                    "user_id": owner,
                    "command_id": task,
                    "lane_id": "main",
                    "actor": "assistant",
                    "kind": "reply",
                    "input_actor": "virtual_user",
                    "input_kind": "input",
                    "input_projection": {
                        "role": "user",
                        "content": prompt,
                        "_isVirtualUser": true,
                        "_msgId": task,
                    },
                    "config": config,
                    "dispatch_worker": true,
                    "dispatch_mode": "conversation_executor",
                    "require_lane_idle": true,
                })
                .as_object(),
                Some(task),
                None,
            )
            .map_err(|error| {
                format!(
                    "materialize dispatch Turn: {}: {}",
                    error.code, error.message
                )
            })?;
        let attempt = &pair["attempt"];
        let turn_id = attempt["turnId"]
            .as_str()
            .ok_or("missing dispatch Turn id")?;
        let attempt_id = attempt["attemptId"]
            .as_str()
            .ok_or("missing dispatch attempt id")?;
        let current = self
            .client
            .query(
                "turn.get",
                json!({"user_id": owner, "conversation_id": conversation, "turn_id": turn_id})
                    .as_object(),
                None,
                None,
            )
            .map_err(|error| format!("read dispatch Turn: {}", error.message))?;
        let terminal = matches!(
            current["status"].as_str(),
            Some("completed" | "failed" | "interrupted" | "truncated" | "superseded" | "cancelled")
        );
        let base_revision = current["projectionRevision"].as_u64().unwrap_or(0);
        Ok(PreparedDispatchTurn {
            turn_id: turn_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            base_revision,
            terminal,
        })
    }

    fn steer_or_enqueue_busy_conversation(
        &self,
        owner: i64,
        conversation: &str,
        key: &str,
        brief: &str,
        config: &Value,
    ) -> Result<BusyWakeOutcome, String> {
        let mut steer_window_closed = false;
        if let Ok(Value::Array(jobs)) = self.client.query(
            "worker_job.active.list",
            json!({
                "user_id": owner,
                "task_kinds": ["conversation-attempt", "conversation-plan"],
            })
            .as_object(),
            None,
            None,
        ) {
            for row in jobs {
                let matches_conv = row
                    .get("conversationId")
                    .or_else(|| row.get("convId"))
                    .or_else(|| row.pointer("/payload/conversationId"))
                    .and_then(Value::as_str)
                    == Some(conversation);
                if !matches_conv {
                    continue;
                }
                let Some(task_id) = row
                    .get("taskId")
                    .or_else(|| row.get("task_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let attempt_id = row
                    .get("attemptId")
                    .or_else(|| row.pointer("/payload/attemptId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        task_id
                            .strip_prefix("conversation-attempt:")
                            .or_else(|| task_id.strip_prefix("conversation-plan:"))
                    });
                if let Some(attempt_id) = attempt_id {
                    let steer_cmd = wake_steer_command_id(key);
                    let steer = self.client.command(
                        "turn.steer.commit",
                        json!({
                            "conversation_id": conversation,
                            "user_id": owner,
                            "attempt_id": attempt_id,
                            "command_id": steer_cmd,
                            "text": brief,
                            "images": [],
                            "author": {
                                "actor": "virtual_user",
                                "text": brief,
                                "origin": {"blockId": "origin", "initiator": "proactive"},
                            },
                        })
                        .as_object(),
                        Some(&steer_cmd),
                        None,
                    );
                    if steer.is_ok() {
                        return Ok(BusyWakeOutcome::Steered(task_id.to_owned()));
                    }
                    steer_window_closed = true;
                }
            }
        }
        // If steer failed because the active attempt just finished, retry
        // `dispatch_worker_turn` once before falling back to the durable queue.
        if steer_window_closed
            && self
                .dispatch_worker_turn(DispatchTurn {
                    owner,
                    conversation,
                    task: key,
                    prompt: brief,
                    config,
                })
                .is_ok()
        {
            return Ok(BusyWakeOutcome::Dispatched);
        }
        let queue_id = format!("q-wake-{}", &sha256_hex(key.as_bytes())[..20]);
        self.client
            .command(
                "queue.enqueue",
                json!({
                    "conv_id": conversation,
                    "user_id": owner,
                    "queue_id": queue_id,
                    "kind": "peer_msg",
                    "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
                    "message": {
                        "role": "user",
                        "content": brief,
                        "text": brief,
                        "_isVirtualUser": true,
                        "_msgId": key,
                        "author": {
                            "actor": "virtual_user",
                            "text": brief,
                            "origin": {"blockId": "origin", "initiator": "proactive"},
                        },
                        "origin": {"blockId": "origin", "initiator": "proactive"},
                    },
                    "config": config,
                    "created_at_ms": now_unix_ms(),
                })
                .as_object(),
                Some(&format!("wake-queue:{queue_id}")),
                None,
            )
            .map_err(|error| format!("enqueue busy wake: {}: {}", error.code, error.message))?;
        Ok(BusyWakeOutcome::Queued)
    }

    fn cancel_conversation_worker_jobs(
        &self,
        owner: i64,
        conversation: &str,
        reason: &str,
    ) -> Vec<String> {
        let mut cancelled = Vec::new();
        let Ok(Value::Array(jobs)) = self.client.query(
            "worker_job.active.list",
            json!({
                "user_id": owner,
                "task_kinds": ["conversation-attempt", "conversation-plan"],
            })
            .as_object(),
            None,
            None,
        ) else {
            return cancelled;
        };
        let now = now_unix_ms();
        for row in jobs {
            let matches_conv = row
                .get("conversationId")
                .or_else(|| row.get("convId"))
                .or_else(|| row.pointer("/payload/conversationId"))
                .and_then(Value::as_str)
                == Some(conversation);
            if !matches_conv {
                continue;
            }
            if let Some(task_id) = row
                .get("taskId")
                .or_else(|| row.get("task_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let payload = json!({
                    "task_id": task_id,
                    "user_id": owner,
                    "now_ms": now,
                    "reason": reason,
                });
                let (payload, cid) = dag_abort_cancel_command_id(owner, task_id, now, payload);
                let _ = self.client.command(
                    "worker_job.request_cancel",
                    payload.as_object(),
                    Some(&cid),
                    None,
                );
                cancelled.push(task_id.to_owned());
            }
        }
        cancelled
    }

    fn load_history_messages(
        &self,
        owner: i64,
        conversation: &str,
        turn_id: &str,
        config: &Map<String, Value>,
    ) -> Vec<Message> {
        let Ok(actor) = u64::try_from(owner) else {
            return Vec::new();
        };
        tofu_core_rs::engine::serve::load_turn_history_messages(
            &self.client,
            actor,
            conversation,
            turn_id,
            config,
        )
        .unwrap_or_default()
    }

    fn worker_lane_branch(&self, owner: i64, conversation: &str) -> Option<String> {
        let conv = self
            .client
            .query(
                "conversation.get",
                json!({"user_id": owner, "conv_id": conversation, "derive_messages": false})
                    .as_object(),
                None,
                None,
            )
            .ok()?;
        conv.pointer("/settings/dagLaneBranch")
            .or_else(|| conv.pointer("/metadata/settings/dagLaneBranch"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    fn persist_worker_checkpoint(
        &self,
        owner: i64,
        conversation: &str,
        turn_id: &str,
        checkpoint_sha: Option<&str>,
        error: Option<&str>,
    ) {
        let key = format!("u{owner}:{conversation}");
        let existing_ver = self
            .client
            .query(
                "record.get",
                json!({
                    "namespace": WORKER_CHECKPOINT_NAMESPACE,
                    "user_id": owner,
                    "key": key,
                })
                .as_object(),
                None,
                None,
            )
            .ok()
            .and_then(|rec| rec.get("version").and_then(Value::as_u64))
            .unwrap_or(0);
        let value = match checkpoint_sha {
            Some(sha) => json!({
                "conversationId": conversation,
                "turnId": turn_id,
                "checkpointSha": sha,
                "recordedAtMs": now_unix_ms(),
            }),
            None => json!({
                "conversationId": conversation,
                "turnId": turn_id,
                "checkpointError": error.unwrap_or("scoped checkpoint failed"),
                "recordedAtMs": now_unix_ms(),
            }),
        };
        let put_payload = json!({
            "namespace": WORKER_CHECKPOINT_NAMESPACE,
            "user_id": owner,
            "key": key,
            "value": value,
            "expected_version": existing_ver,
        });
        let (put_payload, put_cmd_id) = worker_checkpoint_put_command_id(
            owner,
            conversation,
            turn_id,
            existing_ver,
            put_payload,
        );
        let _ = self.client.command(
            "record.put",
            put_payload.as_object(),
            Some(&put_cmd_id),
            None,
        );
        if let Some(sha) = checkpoint_sha {
            if let Ok(turn) = self.client.query(
                "turn.get",
                json!({
                    "user_id": owner,
                    "conversation_id": conversation,
                    "turn_id": turn_id,
                })
                .as_object(),
                None,
                None,
            ) {
                if let (Some(rev), Some(mut proj)) = (
                    turn.get("projectionRevision").and_then(Value::as_u64),
                    turn.get("projection").and_then(Value::as_object).cloned(),
                ) {
                    proj.insert("checkpointSha".into(), json!(sha));
                    let proj_payload = json!({
                        "conversation_id": conversation,
                        "user_id": owner,
                        "turn_id": turn_id,
                        "expected_projection_revision": rev,
                        "projection": Value::Object(proj),
                        "preserve_activity": true,
                    });
                    let (proj_payload, proj_cmd_id) =
                        worker_checkpoint_projection_command_id(owner, turn_id, rev, proj_payload);
                    let _ = self.client.command(
                        "turn.projection.update",
                        proj_payload.as_object(),
                        Some(&proj_cmd_id),
                        None,
                    );
                }
            }
        }
    }
}

impl StorageWorkerConversations {
    /// Strictly read-only worktree inspection used during `durable_worker_probe`:
    /// reads the committed `HEAD` commit when the worker already committed a
    /// checkpoint before process exit, without ever running mutating git
    /// staging/commits or writing back to storage.
    fn recover_checkpoint_from_worktree(
        &self,
        owner: i64,
        _conversation: &str,
        turn: &Value,
    ) -> Option<String> {
        let attempt_id = turn
            .get("currentAttemptId")
            .or_else(|| turn.get("latestAttemptId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let attempt = self
            .client
            .query(
                "turn.attempt.get",
                json!({
                    "user_id": owner,
                    "attempt_id": attempt_id,
                    "include_execution_config": true,
                })
                .as_object(),
                None,
                None,
            )
            .ok()?;
        let cfg = attempt.get("config")?;
        let scopes: Vec<&str> = cfg
            .get("writeScopes")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        if scopes.is_empty() {
            return None;
        }
        let checkout = cfg.get("workspace").and_then(Value::as_str)?;
        let base = cfg.get("dagWorktreeBase").and_then(Value::as_str)?;
        let checkout_path = std::path::Path::new(checkout);
        if !checkout_path.is_dir() {
            return None;
        }
        let head = tofu_project::git_lanes_engine::lanes_head_commit(checkout_path).ok()?;
        if !is_valid_git_sha(&head) || head == base {
            return None;
        }
        Some(head)
    }
}

/// Production port backed by the one native execution host and a worker
/// conversation materializer. When `resident_control` is attached
/// (`tofu-engine serve`), durable DAG workers and coordinator/router wakes are
/// routed through `turn.create_pair(dispatch_worker: true)` + resident control
/// RPCs so they survive `tofu-server` restarts with full tool/stream parity.
pub struct NativeDispatchEffects {
    host: Arc<NativeExecutionHost>,
    conversations: Option<Arc<dyn WorkerConversationPort>>,
    worktree_root: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    resident_control: Option<PathBuf>,
    /// Per-branch lock serializing duplicate replays of the same DAG attempt
    /// without blocking sibling wave workers on other branches.
    branch_locks: FileEditMutex,
}

impl NativeDispatchEffects {
    pub fn new(
        host: Arc<NativeExecutionHost>,
        conversations: Option<Arc<dyn WorkerConversationPort>>,
    ) -> Self {
        Self {
            host,
            conversations,
            worktree_root: None,
            data_dir: None,
            resident_control: None,
            branch_locks: FileEditMutex::new(),
        }
    }

    pub fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }

    pub fn with_resident_control(mut self, path: Option<PathBuf>) -> Self {
        self.resident_control = path;
        self
    }

    fn is_split_process(&self) -> bool {
        self.resident_control.is_some()
    }

    fn classify_coordinator_role(&self, owner: i64, trimmed_project: &str) -> Option<&'static str> {
        if trimmed_project.is_empty() {
            return None;
        }
        let data_dir = self.data_dir.clone().or_else(|| {
            // When `worktree_root` is `<data_dir>/integration/dag-workers`,
            // recover `<data_dir>` cleanly without falling back to path suffixes.
            self.worktree_root
                .as_ref()
                .and_then(|root| root.parent())
                .and_then(|parent| parent.parent())
                .map(PathBuf::from)
        });
        if let Some(data_dir) = data_dir {
            let project_norm =
                tofu_front_host::canonical_normalized_path(std::path::Path::new(trimmed_project));
            let router_root = tofu_front_host::canonical_normalized_path(
                &data_dir.join("router").join(owner.to_string()),
            );
            let watchdog_root =
                tofu_front_host::canonical_normalized_path(&router_root.join(".tofu-watchdog"));
            if project_norm == watchdog_root {
                return Some("watchdog");
            }
            if project_norm == router_root {
                return Some("global_router_l0");
            }
        }
        Some("project_coordinator_l1")
    }

    fn live_resident_endpoint(&self) -> Option<ControlEndpoint> {
        let path = self.resident_control.as_ref()?;
        ControlEndpoint::probe_current_service_state(path)
            .ok()
            .flatten()
    }

    fn lock_branch(&self, project: &str, branch: &str) -> FileEditGuard<'_> {
        // Logical ref key in a dedicated lock table. The final guard evicts
        // it on success, failed registration, replay and cleanup alike.
        let key = PathBuf::from(project).join(format!("refs/heads/{branch}"));
        self.branch_locks.lock_paths(&[key])
    }

    fn cleanup_worktree_branch(
        &self,
        owner: u64,
        project: &str,
        branch: &str,
        command: &VerifyNodeCommand,
    ) {
        let (Some(worktree_root), Some(checkpoint)) =
            (&self.worktree_root, command.checkpoint_sha.as_deref())
        else {
            return;
        };
        let expected = tofu_project::write_lease_arbiter::dag_lane_branch(
            command.dag_revision,
            &command.node_id,
        );
        let legacy = command
            .worker_conv_id
            .strip_prefix(&format!("dag-{owner}-"))
            .is_some_and(|attempt| branch == format!("dag/{owner}/{attempt}"));
        if branch != expected && !legacy {
            return;
        }
        let _branch_guard = self.lock_branch(project, branch);
        if let Err(error) = tofu_project::git_lanes_engine::reclaim_worker_lane(
            std::path::Path::new(project),
            &worktree_root.join(owner.to_string()),
            branch,
            tofu_project::git_lanes_engine::WorkerCleanup::VerifiedDag { checkpoint },
        ) {
            // Publication already succeeded. A retained checkout is recoverable.
            eprintln!("DAG worker cleanup refused for {branch} ({error})");
        }
    }

    pub fn with_worktree_root(mut self, root: PathBuf) -> Self {
        self.worktree_root = Some(root);
        self
    }

    #[cfg(test)]
    fn workspace(
        &self,
        owner: u64,
        project: &str,
        attempt: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<(String, Option<String>), String> {
        self.workspace_with_head(owner, project, attempt, command)
            .map(|(path, branch, _)| (path, branch))
    }

    fn workspace_with_head(
        &self,
        owner: u64,
        project: &str,
        attempt: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<(String, Option<String>, Option<String>), String> {
        match &command.isolation {
            WriteIsolationMode::ReadOnly | WriteIsolationMode::SharedCheckoutDisjoint => {
                Ok((project.into(), None, None))
            }
            WriteIsolationMode::IsolatedTaskWorktree { lane_branch } => {
                if command.write_scopes.is_empty() {
                    return Ok((project.into(), None, None));
                }
                let Some(worktree_root) = &self.worktree_root else {
                    return Err("Dispatch worktree owner unavailable".into());
                };
                let branch = if lane_branch.trim().is_empty() {
                    format!("dag/{owner}/{attempt}")
                } else {
                    lane_branch.trim().to_owned()
                };
                let root = worktree_root.join(owner.to_string());
                let root = root.to_str().ok_or("invalid worktree root")?;
                let environment = HashMap::new();
                let find = || -> Result<Option<(String, Option<String>)>, String> {
                    let entries =
                        tofu_project::git_lanes_engine::lanes_checkouts(project, &environment)
                            .map_err(|error| error.to_string())?;
                    Ok(entries
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|row| row["branch"].as_str() == Some(branch.as_str()))
                        .and_then(|row| {
                            let path = row["path"].as_str()?;
                            if !std::path::Path::new(path).starts_with(root) {
                                return None;
                            }
                            // Git prints an all-zero HEAD for an unborn
                            // branch. It cannot identify a replayable lane.
                            let head = row["head"].as_str()?;
                            if !is_valid_git_sha(head) || head.bytes().all(|b| b == b'0') {
                                return None;
                            }
                            Some((path.to_owned(), Some(head.to_owned())))
                        }))
                };
                let _branch_guard = self.lock_branch(project, &branch);
                // Re-read the registration on failure: another creator
                // may have won since the worker's preflight.
                match tofu_project::git_lanes_engine::create_worker_lane(
                    project,
                    &branch,
                    None,
                    root,
                    &environment,
                ) {
                    Ok(created) => {
                        let head = created
                            .get("head")
                            .and_then(Value::as_str)
                            .filter(|sha| is_valid_git_sha(sha))
                            .map(str::to_owned);
                        created["path"]
                            .as_str()
                            .map(|path| (path.to_owned(), Some(branch.clone()), head))
                            .ok_or_else(|| "missing worktree path".into())
                    }
                    Err(error) => find()?
                        .map(|(path, head)| (path, Some(branch.clone()), head))
                        .ok_or_else(|| error.to_string()),
                }
            }
        }
    }

    /// Deterministic session identity derived from the transition's key, so a
    /// replayed command is the execution host's own `(task_id, attempt_id)`
    /// duplicate rather than a second worker.
    fn identity_parts(
        owner_user_id: u64,
        command: &SpawnWorkerCommand,
    ) -> Result<(String, String, String, String), String> {
        let key = command
            .spawn_idempotency_key
            .strip_prefix("spw:")
            .unwrap_or(command.spawn_idempotency_key.as_str());
        if key.len() < 16
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!(
                "invalid spawn idempotency key {:?}",
                command.spawn_idempotency_key
            ));
        }
        let sanitized_node: String = command
            .node_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let task_id = format!("dag-{owner_user_id}-{key}");
        let conversation_id = task_id.clone();
        let turn_id = format!("dag-r{}-{sanitized_node}", command.dag_revision);
        let attempt_id = key.to_owned();
        Ok((task_id, conversation_id, turn_id, attempt_id))
    }
}

impl DispatchEffectPort for NativeDispatchEffects {
    fn probe_worker(&self, owner: i64, conversation: &str) -> Result<WorkerProbe, String> {
        let actor = u64::try_from(owner).map_err(|_| "invalid owner")?;
        if let Ok(status) = self.host.status(actor, conversation) {
            if status.terminal.is_none() {
                let idle_ms = now_unix_ms().saturating_sub(status.last_activity_at_ms as i64);
                if idle_ms <= DEFAULT_WORKER_LEASE_TTL_MS {
                    return Ok(WorkerProbe::Active);
                }
                // In-process idleness only counts published events, not model
                // generation: a worker that thinks or writes for minutes emits
                // no event, yet its durable worker-job claim is renewed by
                // `HeartbeatGuard` every `HEARTBEAT_INTERVAL_MS` independently
                // of tool steps. Ask that authority before calling a live
                // attempt stalled; an attempt with no live claim still falls
                // through to `Stalled` so the watchdog keeps working.
                let durable = self.conversations.as_ref().and_then(|conversations| {
                    conversations.durable_worker_probe(owner, conversation).ok()
                });
                if matches!(durable, Some(WorkerProbe::Active)) {
                    return Ok(WorkerProbe::Active);
                }
                return Ok(WorkerProbe::Stalled);
            }
        }
        if let Some(endpoint) = self.live_resident_endpoint() {
            if let Ok(resp) =
                CommandControlClient::call(&endpoint, "active_turns", "", actor, json!({}), None)
            {
                if resp["turns"].as_array().is_some_and(|turns| {
                    turns
                        .iter()
                        .any(|turn| turn["conversationId"].as_str() == Some(conversation))
                }) {
                    return Ok(WorkerProbe::Active);
                }
            }
        }
        self.conversations
            .as_ref()
            .ok_or("Dispatch storage unavailable")?
            .durable_worker_probe(owner, conversation)
    }

    /// The resident owner's only monotone output counter for a live attempt:
    /// the events it has published. Those advance only when the turn really
    /// produces output, and stay frozen for a wedged provider stream or an
    /// infinite tool loop — unlike the durable worker-job claim, which
    /// `HeartbeatGuard` renews every `HEARTBEAT_INTERVAL_MS` regardless of turn
    /// progress. The host uses it as forward-progress evidence under
    /// `WORKER_NO_PROGRESS_BUDGET_MS`.
    fn worker_progress(&self, owner: i64, conversation: &str) -> Option<WorkerProgress> {
        let actor = u64::try_from(owner).ok()?;
        if self.is_split_process() {
            if let Some(endpoint) = self.live_resident_endpoint() {
                if let Ok(resp) = CommandControlClient::call(
                    &endpoint,
                    "active_turns",
                    "",
                    actor,
                    json!({}),
                    None,
                ) {
                    if let Some(turn) = resp["turns"].as_array().and_then(|turns| {
                        turns
                            .iter()
                            .find(|t| t["conversationId"].as_str() == Some(conversation))
                    }) {
                        let resident_units = turn
                            .get("publishedEvents")
                            .or_else(|| turn.get("published_events"))
                            .or_else(|| turn.get("assistantUnits"))
                            .or_else(|| turn.get("assistant_units"))
                            .and_then(Value::as_u64);
                        let turn_id = turn
                            .get("turnId")
                            .or_else(|| turn.get("turn_id"))
                            .and_then(Value::as_str);
                        let durable_rev = self
                            .conversations
                            .as_ref()
                            .and_then(|c| c.durable_worker_progress(owner, conversation, turn_id));
                        let units = match (resident_units, durable_rev) {
                            (Some(a), Some(b)) => a.max(b),
                            (Some(a), None) => a,
                            (None, Some(b)) => b,
                            (None, None) => 0,
                        };
                        return Some(WorkerProgress {
                            assistant_units: units,
                        });
                    }
                }
            }
            return None;
        }
        let status = self.host.status(actor, conversation).ok()?;
        if status.terminal.is_some() {
            return None;
        }
        Some(WorkerProgress {
            assistant_units: status.published_events as u64,
        })
    }

    fn verify_node(
        &self,
        owner: i64,
        project: &str,
        command: &VerifyNodeCommand,
    ) -> Result<Option<VerificationOutcome>, String> {
        // Prose/semantic acceptance checks still belong to Coordinator/reviewer
        // verification; return None so the Coordinator is woken immediately.
        if !command.acceptance_checks.is_empty() {
            return Ok(None);
        }
        if command.write_scopes.is_empty() {
            return Ok(None);
        }
        let Some(checkpoint_sha) = command.checkpoint_sha.as_deref() else {
            return Ok(Some(VerificationOutcome {
                passed: false,
                landed_sha: None,
                evidence: "Writable DAG node completed without a scoped checkpoint commit".into(),
            }));
        };
        let actor = u64::try_from(owner)
            .ok()
            .filter(|id| *id > 0)
            .ok_or("invalid owner")?;
        let prefix = format!("dag-{actor}-");
        let Some(attempt) = command.worker_conv_id.strip_prefix(&prefix) else {
            return Ok(None);
        };
        let branch = self
            .conversations
            .as_ref()
            .and_then(|c| c.worker_lane_branch(owner, &command.worker_conv_id))
            .unwrap_or_else(|| format!("dag/{actor}/{attempt}"));
        let project_path = std::path::Path::new(project);
        // SharedCheckoutDisjoint commits directly on the shared checkout without
        // an isolated branch; verify the checkpoint is an ancestor of HEAD.
        if !git_branch_exists(project_path, &branch) {
            if is_git_ancestor(project_path, checkpoint_sha, "HEAD") {
                if let Ok(head) = tofu_project::git_lanes_engine::lanes_head_commit(project_path) {
                    if is_valid_git_sha(&head) {
                        return Ok(Some(VerificationOutcome {
                            passed: true,
                            landed_sha: Some(head),
                            evidence: format!(
                                "Verified shared-checkout scoped checkpoint {checkpoint_sha} in HEAD"
                            ),
                        }));
                    }
                }
            }
            return Ok(Some(VerificationOutcome {
                passed: false,
                landed_sha: None,
                evidence: format!(
                    "Automatic landing refused: branch {branch} does not exist and checkpoint {checkpoint_sha} is not in HEAD"
                ),
            }));
        }
        let environment = HashMap::new();
        // `publication::land` plans lock-free (merge-tree, diff, generated
        // checks) and acquires only the short IndexLock critical section,
        // replanning automatically when a sibling wave worker advances HEAD.
        let landed = tofu_project::git_landing_engine::publication::land(
            project_path,
            &branch,
            &environment,
        );
        match landed {
            Ok(receipt) => match receipt["status"].as_str() {
                Some("landed") => {
                    let landed_sha = receipt
                        .get("commit")
                        .or_else(|| receipt.get("landedCommit"))
                        .and_then(Value::as_str)
                        .filter(|sha| is_valid_git_sha(sha))
                        .map(str::to_owned);
                    let Some(landed_sha) = landed_sha else {
                        return Ok(Some(VerificationOutcome {
                            passed: false,
                            landed_sha: None,
                            evidence: format!(
                                "Automatic landing receipt for {branch} is missing a valid commit SHA"
                            ),
                        }));
                    };
                    self.cleanup_worktree_branch(actor, project, &branch, command);
                    Ok(Some(VerificationOutcome {
                        passed: true,
                        landed_sha: Some(landed_sha),
                        evidence: format!(
                            "Automatically landed scoped checkpoint {checkpoint_sha} from {branch}"
                        ),
                    }))
                }
                Some("already-merged") => {
                    if is_git_ancestor(project_path, checkpoint_sha, "HEAD") {
                        let head = tofu_project::git_lanes_engine::lanes_head_commit(project_path)
                            .ok()
                            .filter(|sha| is_valid_git_sha(sha));
                        if let Some(head) = head {
                            self.cleanup_worktree_branch(actor, project, &branch, command);
                            return Ok(Some(VerificationOutcome {
                                passed: true,
                                landed_sha: Some(head),
                                evidence: format!(
                                    "Scoped checkpoint {checkpoint_sha} from {branch} is already merged into HEAD"
                                ),
                            }));
                        }
                    }
                    Ok(Some(VerificationOutcome {
                        passed: false,
                        landed_sha: None,
                        evidence: format!(
                            "Landing reported already-merged for {branch}, but checkpoint {checkpoint_sha} is not reachable from HEAD"
                        ),
                    }))
                }
                other => {
                    // Refused or unexpected status: preserve the worker worktree
                    // intact for manual inspection/conflict resolution and NEVER
                    // fall back to `lanes_head_commit`.
                    let reason = receipt
                        .get("reason")
                        .or_else(|| receipt.get("message"))
                        .or_else(|| receipt.get("error"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| receipt.to_string());
                    Ok(Some(VerificationOutcome {
                        passed: false,
                        landed_sha: None,
                        evidence: format!(
                            "Automatic landing {} for {branch}: {reason}",
                            other.unwrap_or("refused")
                        ),
                    }))
                }
            },
            Err(error) => Ok(Some(VerificationOutcome {
                passed: false,
                landed_sha: None,
                evidence: format!("Automatic landing failed for {branch}: {error}"),
            })),
        }
    }

    fn wake_coordinator(
        &self,
        owner: i64,
        project: &str,
        conversation: &str,
        key: &str,
        brief: &str,
    ) -> Result<CoordinatorWakeOutcome, String> {
        let actor = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner != 0)
            .ok_or("invalid owner")?;
        let turns = self
            .conversations
            .as_ref()
            .ok_or("Dispatch storage unavailable")?;
        let (model, fallback_model) = turns.coordinator_models(owner, conversation)?;
        let trimmed_project = project.trim();
        let session_role_str = self.classify_coordinator_role(owner, trimmed_project);
        let mut context_map = Map::new();
        if !trimmed_project.is_empty() {
            context_map.insert("projectPath".into(), json!(trimmed_project));
            context_map.insert("workspace".into(), json!(trimmed_project));
        }
        context_map.insert("model".into(), json!(model));
        if let Some(fb) = &fallback_model {
            context_map.insert("fallbackModel".into(), json!(fb));
        }
        if let Some(role_str) = session_role_str {
            context_map.insert("sessionRole".into(), json!(role_str));
        }
        context_map.insert("dagCoordinatorWake".into(), json!(true));
        let context = Value::Object(context_map.clone());

        // Split-process path: branch strictly on topology configuration
        // (`self.is_split_process()`), never silently executing locally inside
        // `tofu-server` while `tofu-engine serve` is restarting. Durable worker
        // jobs committed to storage are claimed automatically on engine restart.
        if self.is_split_process() {
            let live_endpoint = self.live_resident_endpoint();
            match turns.dispatch_worker_turn(DispatchTurn {
                owner,
                conversation,
                task: key,
                prompt: brief,
                config: &context,
            }) {
                Ok(prepared) => {
                    if prepared.terminal {
                        return Ok(CoordinatorWakeOutcome::Noop);
                    }
                    if let Some(endpoint) = &live_endpoint {
                        let _ = CommandControlClient::call(
                            endpoint,
                            "wake",
                            "",
                            actor,
                            json!({}),
                            None,
                        );
                    }
                    return Ok(CoordinatorWakeOutcome::Dispatched);
                }
                Err(error) if error.contains("turn_in_progress") => {
                    match turns.steer_or_enqueue_busy_conversation(
                        owner,
                        conversation,
                        key,
                        brief,
                        &context,
                    )? {
                        BusyWakeOutcome::Steered(task_id) => {
                            if let Some(endpoint) = &live_endpoint {
                                let steer_cmd = wake_steer_command_id(key);
                                let _ = CommandControlClient::call(
                                    endpoint,
                                    "steer",
                                    &task_id,
                                    actor,
                                    json!({
                                        "commandId": steer_cmd,
                                        "text": brief,
                                        "author": {
                                            "actor": "virtual_user",
                                            "text": brief,
                                            "origin": {"blockId": "origin", "initiator": "proactive"},
                                        },
                                    }),
                                    None,
                                );
                            }
                            return Ok(CoordinatorWakeOutcome::Steered);
                        }
                        BusyWakeOutcome::Dispatched => {
                            if let Some(endpoint) = &live_endpoint {
                                let _ = CommandControlClient::call(
                                    endpoint,
                                    "wake",
                                    "",
                                    actor,
                                    json!({}),
                                    None,
                                );
                            }
                            return Ok(CoordinatorWakeOutcome::Dispatched);
                        }
                        BusyWakeOutcome::Queued => {
                            if let Some(endpoint) = &live_endpoint {
                                let _ = CommandControlClient::call(
                                    endpoint,
                                    "wake",
                                    "",
                                    actor,
                                    json!({}),
                                    None,
                                );
                            }
                            return Ok(CoordinatorWakeOutcome::Queued);
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }

        // Embedded single-process fallback when `tofu-engine serve` is absent.
        let PreparedDispatchTurn {
            turn_id,
            attempt_id,
            base_revision,
            terminal,
        } = match turns.prepare_turn(DispatchTurn {
            owner,
            conversation,
            task: key,
            prompt: brief,
            config: &context,
        }) {
            Ok(prepared) => prepared,
            Err(error) if error.contains("turn_in_progress") => {
                match turns.steer_or_enqueue_busy_conversation(
                    owner,
                    conversation,
                    key,
                    brief,
                    &context,
                )? {
                    BusyWakeOutcome::Steered(task_id) => {
                        let steer_cmd = wake_steer_command_id(key);
                        let _ = self.host.steer(SteerRequest {
                            owner_user_id: actor,
                            task_id,
                            command_id: steer_cmd,
                            text: brief.to_owned(),
                            author: Some(json!({
                                "actor": "virtual_user",
                                "text": brief,
                                "origin": {"blockId": "origin", "initiator": "proactive"},
                            })),
                        });
                        return Ok(CoordinatorWakeOutcome::Steered);
                    }
                    BusyWakeOutcome::Dispatched => return Ok(CoordinatorWakeOutcome::Dispatched),
                    BusyWakeOutcome::Queued => return Ok(CoordinatorWakeOutcome::Queued),
                }
            }
            Err(error) => return Err(error),
        };
        if terminal {
            return Ok(CoordinatorWakeOutcome::Noop);
        }
        let mut messages = Vec::new();
        if let Some(role_str) = session_role_str {
            let parsed_role = tofu_core_rs::engine::tools::SessionRole::parse(role_str);
            if let Some(sys) = tofu_core_rs::engine::tools::surface::compose_system_prompt(
                parsed_role,
                &context_map,
                None,
                &[],
            ) {
                messages.push(Message::text(Role::System, sys));
            }
        }
        let history = turns.load_history_messages(owner, conversation, &turn_id, &context_map);
        if !history.is_empty() {
            messages.extend(history.into_iter().filter(|m| m.role != Role::System));
        } else {
            messages.push(Message::text(Role::User, brief.to_owned()));
        }
        self.host
            .start(StartRequest {
                identity: TaskIdentity {
                    owner_user_id: actor,
                    task_id: key.into(),
                    conversation_id: conversation.into(),
                    turn_id,
                    attempt_id,
                },
                model,
                fallback_model,
                auto_turn_retry_max: tofu_core_rs::engine::fallback::AUTO_TURN_RETRY_MAX,
                messages,
                content: String::new(),
                base_revision,
                context,
            })
            .map(|_| CoordinatorWakeOutcome::Dispatched)
            .map_err(|error| format!("{:?}: {}", error.code(), error.detail()))
    }

    fn notify_steer(
        &self,
        owner: i64,
        task_id: &str,
        command_id: &str,
        text: &str,
        author: Option<&Value>,
    ) -> bool {
        let Ok(actor) = u64::try_from(owner) else {
            return false;
        };
        if actor == 0 || task_id.is_empty() {
            return false;
        }
        if let Some(endpoint) = self.live_resident_endpoint() {
            let mut params = Map::new();
            params.insert("commandId".into(), json!(command_id));
            params.insert("text".into(), json!(text));
            if let Some(author) = author {
                params.insert("author".into(), author.clone());
            }
            if CommandControlClient::call(
                &endpoint,
                "steer",
                task_id,
                actor,
                Value::Object(params),
                None,
            )
            .is_ok_and(|res| res["steered"] == true)
            {
                return true;
            }
        }
        self.host
            .steer(SteerRequest {
                owner_user_id: actor,
                task_id: task_id.to_owned(),
                command_id: command_id.to_owned(),
                text: text.to_owned(),
                author: author.cloned(),
            })
            .is_ok()
    }

    fn wake_resident(&self, owner: i64) -> bool {
        let Ok(actor) = u64::try_from(owner) else {
            return false;
        };
        if actor == 0 {
            return false;
        }
        let Some(endpoint) = self.live_resident_endpoint() else {
            return false;
        };
        CommandControlClient::call(&endpoint, "wake", "", actor, json!({}), None).is_ok()
    }

    fn abort_worker(
        &self,
        owner_user_id: i64,
        _project_path: &str,
        command: &AbortWorkerCommand,
    ) -> Result<(), String> {
        let owner = u64::try_from(owner_user_id)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| "invalid owner".to_owned())?;
        let reason = if command.reason.trim().is_empty() {
            "dag_abort"
        } else {
            command.reason.trim()
        };
        let aborted = self
            .host
            .abort_conversation(owner, &command.worker_conv_id, reason)
            .map(|_| ())
            .or_else(|error| match error {
                crate::execution_host::HostError::TaskNotFound { .. }
                | crate::execution_host::HostError::TaskNotRunning { .. } => Ok(()),
                error => Err(format!("{:?}", error.code())),
            });
        // Cancel any durable worker jobs for this worker conversation and
        // forward `"abort"` RPC to `tofu-engine serve` when split-process.
        let mut resident_tasks = self
            .conversations
            .as_ref()
            .map(|c| {
                c.cancel_conversation_worker_jobs(owner_user_id, &command.worker_conv_id, reason)
            })
            .unwrap_or_default();
        if let Some(endpoint) = self.live_resident_endpoint() {
            if let Ok(resp) =
                CommandControlClient::call(&endpoint, "active_turns", "", owner, json!({}), None)
            {
                if let Some(turns) = resp["turns"].as_array() {
                    for turn in turns {
                        if turn["conversationId"].as_str() == Some(command.worker_conv_id.as_str())
                        {
                            if let Some(tid) = turn
                                .get("id")
                                .or_else(|| turn.get("taskId"))
                                .and_then(Value::as_str)
                            {
                                if !resident_tasks.iter().any(|existing| existing == tid) {
                                    resident_tasks.push(tid.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            for task_id in &resident_tasks {
                let _ = CommandControlClient::call(
                    &endpoint,
                    "abort",
                    task_id,
                    owner,
                    json!({"reason": reason}),
                    None,
                );
            }
            let _ = CommandControlClient::call(
                &endpoint,
                "abort_conversation_background_commands",
                "",
                owner,
                json!({
                    "conversationId": command.worker_conv_id,
                    "reason": reason,
                }),
                None,
            );
        }
        // Cancellation can still be in flight in the resident engine. Only a
        // verified terminal checkpoint grants automatic removal.
        aborted
    }

    fn spawn_worker(
        &self,
        owner_user_id: i64,
        project_path: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<(), String> {
        let owner = u64::try_from(owner_user_id)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| "invalid owner".to_owned())?;
        let model = command
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| {
                format!(
                    "dag_worker_model_missing: node {} did not declare a worker model",
                    command.node_id
                )
            })?
            .to_owned();
        let (task_id, conversation_id, _, logical_attempt) = Self::identity_parts(owner, command)?;
        let conversations = self.conversations.as_ref().ok_or_else(|| {
            "dag_worker_storage_unavailable: the composition has no storage authority to \
             materialize the worker conversation"
                .to_owned()
        })?;
        conversations.ensure_worker_conversation(
            owner_user_id,
            project_path,
            &conversation_id,
            command,
        )?;
        let (workspace, lane_branch, resolved_head) =
            self.workspace_with_head(owner, project_path, &logical_attempt, command)?;
        let fallback_model = conversations.fallback_model(owner_user_id, &conversation_id);
        let isolation_label = match &command.isolation {
            WriteIsolationMode::ReadOnly => "read_only",
            WriteIsolationMode::SharedCheckoutDisjoint => "shared_checkout_disjoint",
            WriteIsolationMode::IsolatedTaskWorktree { .. } => "isolated_task_worktree",
        };
        let mut context = json!({
            "workspace": workspace,
            "model": model,
            "dagSpawnAttempt": logical_attempt,
            "projectPath": project_path,
            "dagNodeId": command.node_id,
            "dagRevision": command.dag_revision,
            "sessionRole": "task_worker_l2",
            "workerReadOnly": command.write_scopes.is_empty(),
            "dagIsolation": isolation_label,
            "readScopes": command.read_scopes,
            "writeScopes": command.write_scopes,
            "acceptanceChecks": command.acceptance_checks,
        });
        if let Some(fb) = &fallback_model {
            context["fallbackModel"] = json!(fb);
        }
        if let Some(branch) = &lane_branch {
            context["dagLaneBranch"] = json!(branch);
        }
        if !command.write_scopes.is_empty() {
            let base = match resolved_head {
                Some(head) => head,
                None => tofu_project::git_lanes_engine::lanes_head_commit(std::path::Path::new(
                    &workspace,
                ))
                .map_err(|error| error.to_string())?,
            };
            context["dagWorktreeBase"] = json!(base);
        }
        // Split-process path: branch strictly on topology configuration so a
        // transient engine restart commits the durable worker job for claim on
        // restart instead of silently executing inside `tofu-server`.
        if self.is_split_process() {
            let prepared = conversations.dispatch_worker_turn(DispatchTurn {
                owner: owner_user_id,
                conversation: &conversation_id,
                task: &task_id,
                prompt: &command.frozen_task_prompt,
                config: &context,
            })?;
            if !prepared.terminal {
                if let Some(endpoint) = self.live_resident_endpoint() {
                    let _ =
                        CommandControlClient::call(&endpoint, "wake", "", owner, json!({}), None);
                }
            }
            return Ok(());
        }
        let PreparedDispatchTurn {
            turn_id,
            attempt_id,
            base_revision,
            terminal,
        } = conversations.prepare_turn(DispatchTurn {
            owner: owner_user_id,
            conversation: &conversation_id,
            task: &task_id,
            prompt: &command.frozen_task_prompt,
            config: &context,
        })?;
        if terminal {
            return Ok(());
        }
        let mut messages = Vec::with_capacity(2);
        if let Some(sys_prompt) = context.as_object().and_then(|cfg| {
            tofu_core_rs::engine::tools::surface::compose_system_prompt(
                tofu_core_rs::engine::tools::SessionRole::TaskWorkerL2,
                cfg,
                None,
                &[],
            )
        }) {
            messages.push(Message::text(Role::System, sys_prompt));
        }
        messages.push(Message::text(
            Role::User,
            command.frozen_task_prompt.clone(),
        ));
        self.host
            .start(StartRequest {
                identity: TaskIdentity {
                    owner_user_id: owner,
                    task_id,
                    conversation_id,
                    turn_id,
                    attempt_id,
                },
                model,
                fallback_model,
                auto_turn_retry_max: tofu_core_rs::engine::fallback::AUTO_TURN_RETRY_MAX,
                messages,
                content: String::new(),
                base_revision,
                context,
            })
            .map(|_| ())
            .map_err(|error| format!("{:?}: {}", error.code(), error.detail()))
    }
}

/// Capture the worker's isolated checkout and prove that its result only
/// touches paths admitted by the frozen node specification.
pub(crate) fn scoped_checkpoint(task: &StartRequest) -> Result<String, String> {
    let checkout = task.context["workspace"]
        .as_str()
        .ok_or("Missing worker worktree")?;
    let base = task.context["dagWorktreeBase"]
        .as_str()
        .ok_or("Missing worker worktree base")?;
    let scopes = task.context["writeScopes"]
        .as_array()
        .ok_or("Missing worker write scopes")?;
    let scopes: Vec<&str> = scopes
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()
        .ok_or("Invalid worker write scopes")?;
    tofu_project::git_lanes_engine::lanes_scoped_checkpoint(checkout, base, &scopes)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
#[path = "dispatch_effects_tests.rs"]
mod tests;
