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
    fn recover_checkpoint_from_worktree(
        &self,
        owner: i64,
        conversation: &str,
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
        if !std::path::Path::new(checkout).is_dir() {
            return None;
        }
        let sha = tofu_project::git_lanes_engine::lanes_scoped_checkpoint(checkout, base, &scopes)
            .ok()?;
        if !is_valid_git_sha(&sha) {
            return None;
        }
        if let Some(turn_id) = turn.get("turnId").and_then(Value::as_str) {
            self.persist_worker_checkpoint(owner, conversation, turn_id, Some(&sha), None);
        }
        Some(sha)
    }
}

/// Production port backed by the one native execution host and a worker
/// conversation materializer. When `resident_control` is attached and live
/// (`tofu-engine serve`), durable DAG workers and coordinator/router wakes are
/// routed through `turn.create_pair(dispatch_worker: true)` + resident control
/// RPCs so they survive `tofu-server` restarts with full tool/stream parity.
pub struct NativeDispatchEffects {
    host: Arc<NativeExecutionHost>,
    conversations: Option<Arc<dyn WorkerConversationPort>>,
    worktree_root: Option<PathBuf>,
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
            resident_control: None,
            branch_locks: FileEditMutex::new(),
        }
    }

    pub fn with_resident_control(mut self, path: Option<PathBuf>) -> Self {
        self.resident_control = path;
        self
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
        let session_role_str: Option<&str> = if trimmed_project.is_empty() {
            None
        } else {
            let norm = trimmed_project.trim_end_matches('/');
            let router_suffix = format!("/router/{owner}");
            let watchdog_suffix = format!("/router/{owner}/.tofu-watchdog");
            if norm.ends_with(&watchdog_suffix) {
                Some("watchdog")
            } else if norm.ends_with(&router_suffix) {
                Some("global_router_l0")
            } else {
                Some("project_coordinator_l1")
            }
        };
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

        // Split-process path: when `tofu-engine serve` is live, dispatch via
        // `turn.create_pair(dispatch_worker: true, dispatch_mode: "conversation_executor")`
        // + `"wake"` RPC so every wake survives restarts with full MCP/search/stream parity.
        if let Some(endpoint) = self.live_resident_endpoint() {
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
                    let _ =
                        CommandControlClient::call(&endpoint, "wake", "", actor, json!({}), None);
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
                            let steer_cmd = wake_steer_command_id(key);
                            let _ = CommandControlClient::call(
                                &endpoint,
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
                            return Ok(CoordinatorWakeOutcome::Steered);
                        }
                        BusyWakeOutcome::Dispatched => {
                            let _ = CommandControlClient::call(
                                &endpoint,
                                "wake",
                                "",
                                actor,
                                json!({}),
                                None,
                            );
                            return Ok(CoordinatorWakeOutcome::Dispatched);
                        }
                        BusyWakeOutcome::Queued => {
                            // Enqueued into the durable queue; wake resident engine
                            // immediately so an idle lane drains without delay.
                            let _ = CommandControlClient::call(
                                &endpoint,
                                "wake",
                                "",
                                actor,
                                json!({}),
                                None,
                            );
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
            .is_ok()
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
        // Split-process path: route durable DAG workers into `tofu-engine serve`
        // via `turn.create_pair(dispatch_worker: true)` + `"wake"` RPC.
        if let Some(endpoint) = self.live_resident_endpoint() {
            let prepared = conversations.dispatch_worker_turn(DispatchTurn {
                owner: owner_user_id,
                conversation: &conversation_id,
                task: &task_id,
                prompt: &command.frozen_task_prompt,
                config: &context,
            })?;
            if !prepared.terminal {
                let _ = CommandControlClient::call(&endpoint, "wake", "", owner, json!({}), None);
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
mod tests {
    use super::*;
    use crate::execution_host::{NullEventSink, SessionLauncher, SessionReport, TaskControl};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tofu_project::write_lease_arbiter::WriteIsolationMode;

    struct CountingBlockingLauncher {
        launches: AtomicUsize,
    }

    impl SessionLauncher for CountingBlockingLauncher {
        fn launch(
            &self,
            task: &StartRequest,
            _control: Arc<TaskControl>,
            cancel: crate::execution_host::CancelToken,
            _sink: Arc<dyn crate::execution_host::EventSink>,
        ) -> Result<SessionReport, crate::execution_host::HostError> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            while !cancel.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "aborted",
                terminal_committed: true,
                finish_reason: Some("aborted".to_owned()),
                content: String::new(),
                error_kind: None,
                error_detail: None,
                requests: 0,
                tools: Vec::new(),
                published_events: 0,
            })
        }
    }

    #[derive(Default)]
    struct RecordingConversations {
        ensured: AtomicUsize,
        branch: Option<String>,
    }

    impl WorkerConversationPort for RecordingConversations {
        fn worker_lane_branch(&self, _: i64, _: &str) -> Option<String> {
            self.branch.clone()
        }

        fn ensure_worker_conversation(
            &self,
            _owner_user_id: i64,
            _project_path: &str,
            _conversation_id: &str,
            _command: &SpawnWorkerCommand,
        ) -> Result<(), String> {
            self.ensured.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn command(key: &str, model: Option<&str>) -> SpawnWorkerCommand {
        SpawnWorkerCommand {
            spawn_idempotency_key: format!("spw:{key}"),
            node_id: "w1/api".into(),
            dag_revision: 7,
            wave_index: 1,
            isolation: WriteIsolationMode::ReadOnly,
            frozen_task_prompt: "Implement the endpoint".into(),
            read_scopes: vec!["src".into()],
            write_scopes: vec![],
            acceptance_checks: vec!["cargo test".into()],
            model: model.map(str::to_owned),
        }
    }

    #[test]
    fn identity_is_deterministic_and_path_safe() {
        let key = "0123456789abcdef0123456789abcdef";
        let (task, conversation, turn, attempt) =
            NativeDispatchEffects::identity_parts(7, &command(key, Some("m"))).unwrap();
        assert_eq!(task, format!("dag-7-{key}"));
        assert_eq!(conversation, task);
        assert_ne!(
            task,
            NativeDispatchEffects::identity_parts(8, &command(key, Some("m")))
                .unwrap()
                .0
        );
        assert_eq!(turn, "dag-r7-w1-api");
        assert_eq!(attempt, key);
        assert_eq!(
            (task, conversation, turn, attempt),
            NativeDispatchEffects::identity_parts(7, &command(key, Some("m"))).unwrap()
        );
        assert!(NativeDispatchEffects::identity_parts(7, &command("../x", Some("m"))).is_err());
    }

    #[test]
    fn spawn_is_idempotent_and_abort_resolves_the_same_conversation() {
        let launcher = Arc::new(CountingBlockingLauncher {
            launches: AtomicUsize::new(0),
        });
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            launcher.clone(),
            Arc::new(NullEventSink),
        ));
        let conversations = Arc::new(RecordingConversations::default());
        let port = NativeDispatchEffects::new(
            Arc::clone(&host),
            Some(Arc::clone(&conversations) as Arc<dyn WorkerConversationPort>),
        );
        let key = "0123456789abcdef0123456789abcdef";
        let command = command(key, Some("worker-model"));

        port.spawn_worker(7, "/workspace/p1", &command)
            .expect("first spawn starts the session");
        port.spawn_worker(7, "/workspace/p1", &command)
            .expect("a replayed spawn is the host's duplicate");
        for _ in 0..100 {
            if launcher.launches.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(launcher.launches.load(Ordering::SeqCst), 1);
        assert_eq!(conversations.ensured.load(Ordering::SeqCst), 2);

        port.abort_worker(
            7,
            "/workspace/p1",
            &AbortWorkerCommand {
                node_id: "w1/api".into(),
                worker_conv_id: format!("dag-7-{key}"),
                reason: "parked for redline".into(),
            },
        )
        .expect("the worker is addressed by its conversation");
        let report = crate::execution_host::wait_for_terminal(
            host.as_ref(),
            7,
            &format!("dag-7-{key}"),
            std::time::Duration::from_secs(2),
        )
        .expect("abort_worker must actually stop the running worker")
        .expect("worker report must be present");
        assert_eq!(report.terminal, "aborted");
    }

    #[test]
    fn a_node_without_a_model_or_conversation_owner_fails_typed() {
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            Arc::new(CountingBlockingLauncher {
                launches: AtomicUsize::new(0),
            }),
            Arc::new(NullEventSink),
        ));
        let key = "0123456789abcdef0123456789abcdef";
        let without_model = NativeDispatchEffects::new(
            Arc::clone(&host),
            Some(Arc::new(RecordingConversations::default())),
        );
        let error = without_model
            .spawn_worker(7, "/workspace/p1", &command(key, None))
            .unwrap_err();
        assert!(error.contains("dag_worker_model_missing"), "{error}");

        let with_model_but_no_storage = NativeDispatchEffects::new(Arc::clone(&host), None);
        let error = with_model_but_no_storage
            .spawn_worker(7, "/workspace/p1", &command(key, Some("worker-model")))
            .unwrap_err();
        assert!(error.contains("dag_worker_storage_unavailable"), "{error}");
    }

    fn init_temp_git_repo(name: &str) -> tempfile::TempDir {
        use std::io::Write;
        let dir = tempfile::Builder::new().prefix(name).tempdir().unwrap();
        std::fs::write(dir.path().join("shared.txt"), "base line\n").unwrap();
        let options = tofu_project::git_lanes_engine::ManagedFolderOptions {
            apply: true,
            ..Default::default()
        };
        tofu_project::git_lanes_engine::prepare_managed_folder(dir.path(), &options, || Ok(()))
            .expect("prepare managed git repo");
        let mut cfg = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/config"))
            .expect("open git config");
        writeln!(
            cfg,
            "\n[user]\n\tname = ToFu Test\n\temail = test@tofu.local"
        )
        .expect("write git user config");
        dir
    }

    #[test]
    fn workspace_honors_shared_checkout_disjoint_vs_isolated_worktree() {
        let repo = init_temp_git_repo("tofu-dag-iso-repo-");
        let worktrees = tempfile::tempdir().unwrap();
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            Arc::new(CountingBlockingLauncher {
                launches: AtomicUsize::new(0),
            }),
            Arc::new(NullEventSink),
        ));
        let port = NativeDispatchEffects::new(host, None)
            .with_worktree_root(worktrees.path().to_path_buf());
        let project = repo.path().to_str().unwrap();

        let mut shared_cmd = command("0123456789abcdef0123456789abcdef", Some("m"));
        shared_cmd.write_scopes = vec!["shared.txt".into()];
        shared_cmd.isolation = WriteIsolationMode::SharedCheckoutDisjoint;
        let (ws_shared, branch_shared) = port
            .workspace(7, project, "attempt-shared", &shared_cmd)
            .unwrap();
        assert_eq!(ws_shared, project);
        assert!(branch_shared.is_none());

        let mut iso_cmd = command("fedcba9876543210fedcba9876543210", Some("m"));
        iso_cmd.write_scopes = vec!["shared.txt".into()];
        iso_cmd.isolation = WriteIsolationMode::IsolatedTaskWorktree {
            lane_branch: "dag/7/custom-lane".into(),
        };
        let (ws_iso, branch_iso) = port.workspace(7, project, "attempt-iso", &iso_cmd).unwrap();
        assert_ne!(ws_iso, project);
        assert!(std::path::Path::new(&ws_iso).is_dir());
        assert_eq!(branch_iso.as_deref(), Some("dag/7/custom-lane"));
        assert_eq!(port.branch_locks.active_entry_count(), 0);
        let (replay, replay_branch, replay_head) = port
            .workspace_with_head(7, project, "attempt-iso", &iso_cmd)
            .unwrap();
        assert_eq!(replay, ws_iso);
        assert_eq!(replay_branch, branch_iso);
        // A replay must not leave a second reservation.
        assert_eq!(
            std::fs::read_dir(worktrees.path().join("7"))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(port.branch_locks.active_entry_count(), 0);
        assert_eq!(
            replay_head.unwrap(),
            tofu_project::git_lanes_engine::lanes_head_commit(repo.path()).unwrap()
        );

        // An attached HEAD can claim a name before a first commit exists.
        // It is not a completed registration the DAG may resume.
        let unborn = "dag/7/unborn";
        assert!(std::process::Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .current_dir(&ws_iso)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "symbolic-ref",
                "HEAD",
                &format!("refs/heads/{unborn}")
            ])
            .status()
            .unwrap()
            .success());
        iso_cmd.isolation = WriteIsolationMode::IsolatedTaskWorktree {
            lane_branch: unborn.into(),
        };
        assert!(port
            .workspace_with_head(7, project, "attempt-new", &iso_cmd)
            .is_err());
        assert!(!git_branch_exists(repo.path(), unborn));
        assert_eq!(port.branch_locks.active_entry_count(), 0);
    }

    #[test]
    fn verified_dag_cleanup_reclaims_only_the_clean_checkpoint() {
        check_dag_cleanup(false);
    }

    #[test]
    fn verified_dag_cleanup_retires_the_published_node_branch() {
        check_dag_cleanup(true);
    }

    fn check_dag_cleanup(publish: bool) {
        let repo = init_temp_git_repo("dag-settled-");
        let worktrees = tempfile::tempdir().unwrap();
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            Arc::new(CountingBlockingLauncher {
                launches: AtomicUsize::new(0),
            }),
            Arc::new(NullEventSink),
        ));
        let project = repo.path().to_str().unwrap();
        let key = "abcde0123456789abcdef01234567890";
        let mut cmd = command(key, Some("m"));
        let branch = if publish {
            tofu_project::write_lease_arbiter::dag_lane_branch(cmd.dag_revision, &cmd.node_id)
        } else {
            format!("dag/7/{key}")
        };
        let conversations = RecordingConversations {
            branch: publish.then(|| branch.clone()),
            ..Default::default()
        };
        let port = NativeDispatchEffects::new(host, Some(Arc::new(conversations)))
            .with_worktree_root(worktrees.path().to_path_buf());
        cmd.write_scopes = vec!["shared.txt".into()];
        cmd.isolation = WriteIsolationMode::IsolatedTaskWorktree {
            lane_branch: branch.clone(),
        };
        let (ws, _, head) = port.workspace_with_head(7, project, key, &cmd).unwrap();
        let ws = PathBuf::from(ws);
        let head = if publish {
            std::fs::write(ws.join("shared.txt"), "published\n").unwrap();
            Some(
                tofu_project::git_lanes_engine::lanes_scoped_checkpoint(
                    ws.to_str().unwrap(),
                    head.as_deref().unwrap(),
                    &["shared.txt"],
                )
                .unwrap(),
            )
        } else {
            port.abort_worker(
                7,
                project,
                &AbortWorkerCommand {
                    node_id: cmd.node_id.clone(),
                    worker_conv_id: format!("dag-7-{key}"),
                    reason: "cancel requested".into(),
                },
            )
            .unwrap();
            assert!(ws.is_dir(), "abort alone cannot authorize removal");
            head
        };
        let verify = || {
            port.verify_node(
                7,
                project,
                &VerifyNodeCommand {
                    dag_revision: 7,
                    node_id: cmd.node_id.clone(),
                    worker_conv_id: format!("dag-7-{key}"),
                    checkpoint_sha: head.clone(),
                    write_scopes: cmd.write_scopes.clone(),
                    acceptance_checks: vec![],
                },
            )
            .unwrap()
            .unwrap()
        };
        if !publish {
            std::fs::write(ws.join("keep"), "untracked").unwrap();
            let _ = verify();
            assert_eq!(std::fs::read(ws.join("keep")).unwrap(), b"untracked");
            std::fs::remove_file(ws.join("keep")).unwrap();
        }
        assert!(verify().passed);
        if publish {
            assert_eq!(
                std::fs::read(repo.path().join("shared.txt")).unwrap(),
                b"published\n"
            );
        }
        assert!(!ws.exists(), "verified clean DAG checkout leaked");
        assert!(!git_branch_exists(repo.path(), &branch));
        assert!(verify().passed, "replay after cleanup must be idempotent");
    }

    #[test]
    fn verify_node_refusal_preserves_worktree_and_returns_failed() {
        let repo = init_temp_git_repo("tofu-dag-refuse-repo-");
        let worktrees = tempfile::tempdir().unwrap();
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            Arc::new(CountingBlockingLauncher {
                launches: AtomicUsize::new(0),
            }),
            Arc::new(NullEventSink),
        ));
        let port = NativeDispatchEffects::new(host, None)
            .with_worktree_root(worktrees.path().to_path_buf());
        let project = repo.path().to_str().unwrap();
        let key = "abcdef0123456789abcdef0123456789";

        let mut iso_cmd = command(key, Some("m"));
        iso_cmd.write_scopes = vec!["shared.txt".into()];
        iso_cmd.isolation = WriteIsolationMode::IsolatedTaskWorktree {
            lane_branch: format!("dag/7/{key}"),
        };
        let (ws_iso, _) = port.workspace(7, project, key, &iso_cmd).unwrap();
        let base_sha =
            tofu_project::git_lanes_engine::lanes_head_commit(std::path::Path::new(&ws_iso))
                .unwrap();

        // Create conflicting edits on BOTH the worker branch and main HEAD.
        std::fs::write(
            std::path::Path::new(&ws_iso).join("shared.txt"),
            "worker change\n",
        )
        .unwrap();
        let ckpt_sha = tofu_project::git_lanes_engine::lanes_scoped_checkpoint(
            &ws_iso,
            &base_sha,
            &["shared.txt"],
        )
        .unwrap();
        std::fs::write(repo.path().join("shared.txt"), "main conflicting change\n").unwrap();
        let _main_sha = tofu_project::git_lanes_engine::lanes_scoped_checkpoint(
            project,
            &base_sha,
            &["shared.txt"],
        )
        .unwrap();

        let outcome = port
            .verify_node(
                7,
                project,
                &VerifyNodeCommand {
                    dag_revision: 1,
                    node_id: "n1".into(),
                    worker_conv_id: format!("dag-7-{key}"),
                    checkpoint_sha: Some(ckpt_sha),
                    write_scopes: vec!["shared.txt".into()],
                    acceptance_checks: vec![],
                },
            )
            .unwrap()
            .expect("verification outcome");
        assert!(!outcome.passed, "conflicting land must refuse: {outcome:?}");
        assert!(outcome.landed_sha.is_none());
        // Refused worktree MUST remain intact on disk for inspection/resolution.
        assert!(
            std::path::Path::new(&ws_iso).is_dir(),
            "refused landing must not delete worktree {ws_iso}"
        );
    }

    #[test]
    fn split_process_spawn_and_busy_wake_route_through_resident_control() {
        use tofu_core_rs::engine::resident::{
            ActiveTurnRegistry, CommandControlServer, ControlHandler, ControlRequest,
        };

        struct RecordingHandler {
            wakes: AtomicUsize,
            steers: Mutex<Vec<(String, String)>>,
        }

        impl ControlHandler for RecordingHandler {
            fn handle(&self, request: &ControlRequest, _closing: bool) -> Result<Value, String> {
                match request.method.as_str() {
                    "wake" => {
                        self.wakes.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"woken": true}))
                    }
                    "steer" => {
                        let text = request.params["text"].as_str().unwrap_or("").to_owned();
                        self.steers
                            .lock()
                            .unwrap()
                            .push((request.task_id.clone(), text));
                        Ok(json!({"accepted": true}))
                    }
                    "health" => Ok(json!({"state": "ready"})),
                    _ => Ok(json!({"ok": true})),
                }
            }
        }

        struct SplitConversations {
            dispatched: AtomicUsize,
            steered: AtomicUsize,
            busy_wake: bool,
        }

        impl WorkerConversationPort for SplitConversations {
            fn ensure_worker_conversation(
                &self,
                _owner: i64,
                _project: &str,
                _conv: &str,
                _cmd: &SpawnWorkerCommand,
            ) -> Result<(), String> {
                Ok(())
            }

            fn coordinator_model(&self, _owner: i64, _conv: &str) -> Result<String, String> {
                Ok("coord-model".into())
            }

            fn dispatch_worker_turn(
                &self,
                turn: DispatchTurn<'_>,
            ) -> Result<PreparedDispatchTurn, String> {
                if self.busy_wake && turn.conversation == "coord-busy" {
                    return Err("materialize dispatch Turn: turn_in_progress: busy".into());
                }
                self.dispatched.fetch_add(1, Ordering::SeqCst);
                Ok(PreparedDispatchTurn {
                    turn_id: "t-split".into(),
                    attempt_id: "a-split".into(),
                    base_revision: 1,
                    terminal: false,
                })
            }

            fn steer_or_enqueue_busy_conversation(
                &self,
                _owner: i64,
                _conv: &str,
                _key: &str,
                _brief: &str,
                _cfg: &Value,
            ) -> Result<BusyWakeOutcome, String> {
                self.steered.fetch_add(1, Ordering::SeqCst);
                Ok(BusyWakeOutcome::Steered(
                    "conversation-attempt:att-busy".into(),
                ))
            }
        }

        let registry = ActiveTurnRegistry::new();
        let handler = Arc::new(RecordingHandler {
            wakes: AtomicUsize::new(0),
            steers: Mutex::default(),
        });
        let server = CommandControlServer::start_with_token(
            "svc-split-test",
            "tok-split-test",
            handler.clone(),
            Some(registry),
        )
        .unwrap();
        let ep = server.endpoint().clone();
        let tmp = tempfile::tempdir().unwrap();
        let state_path = tmp.path().join("execution-service.json");
        let mut state = json!({
            "format": "tofu.execution-service/v1",
            "serviceId": ep.service_id,
            "state": "ready",
            "commandControl": ep.to_json(),
            "pid": std::process::id(),
        });
        #[cfg(target_os = "linux")]
        {
            if let Some(started) =
                tofu_core_rs::engine::serve::read_proc_start_ticks(std::process::id())
            {
                state["processStartTime"] = json!(started);
            }
        }
        std::fs::write(&state_path, state.to_string()).unwrap();

        let launcher = Arc::new(CountingBlockingLauncher {
            launches: AtomicUsize::new(0),
        });
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            launcher.clone(),
            Arc::new(NullEventSink),
        ));
        let convs = Arc::new(SplitConversations {
            dispatched: AtomicUsize::new(0),
            steered: AtomicUsize::new(0),
            busy_wake: true,
        });
        let port = NativeDispatchEffects::new(host, Some(convs.clone()))
            .with_resident_control(Some(state_path));

        // 1. spawn_worker routes via dispatch_worker_turn + resident "wake", NOT local host!
        let key = "11223344556677881122334455667788";
        port.spawn_worker(7, "/workspace/p1", &command(key, Some("m")))
            .unwrap();
        assert_eq!(convs.dispatched.load(Ordering::SeqCst), 1);
        assert_eq!(handler.wakes.load(Ordering::SeqCst), 1);
        assert_eq!(launcher.launches.load(Ordering::SeqCst), 0);

        // 2. busy wake_coordinator falls back cleanly to steer + resident "steer" RPC!
        port.wake_coordinator(7, "/workspace/p1", "coord-busy", "wake-k1", "Check DAG")
            .unwrap();
        assert_eq!(convs.steered.load(Ordering::SeqCst), 1);
        let steers = handler.steers.lock().unwrap();
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].0, "conversation-attempt:att-busy");
        assert_eq!(steers[0].1, "Check DAG");

        server.close();
    }

    #[test]
    fn storage_worker_conversation_reads_use_derive_messages_false() {
        let auth = crate::test_support::TestAuthority::start(7);
        auth.set_fault(|op, payload| {
            if op == "conversation.get"
                && (payload.get("include_messages").is_some()
                    || payload.get("derive_messages") != Some(&json!(false)))
            {
                return Some("database_protocol_error");
            }
            None
        });
        let client = auth.client();
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": "coord-1",
                    "user_id": 7,
                    "title": "Coordinator",
                    "settings": {
                        "model": "gpt-5.4",
                        "fallbackModel": "gpt-5.4-mini",
                        "dagLaneBranch": "lane/feature-x"
                    }
                })
                .as_object(),
                Some("create-coord-1"),
                None,
            )
            .unwrap();

        let convs = StorageWorkerConversations::new(client);
        let cmd = command("aabbccddeeff00112233445566778899", Some("gpt-5.4"));
        // Worker existence check on both missing (create) and existing paths.
        convs
            .ensure_worker_conversation(7, "/workspace/p1", "worker-1", &cmd)
            .unwrap();
        convs
            .ensure_worker_conversation(7, "/workspace/p1", "worker-1", &cmd)
            .unwrap();
        assert_eq!(
            convs.coordinator_models(7, "coord-1").unwrap(),
            ("gpt-5.4".to_owned(), Some("gpt-5.4-mini".to_owned()))
        );
        assert_eq!(
            convs.fallback_model(7, "coord-1"),
            Some("gpt-5.4-mini".to_owned())
        );
        assert_eq!(
            convs.worker_lane_branch(7, "coord-1"),
            Some("lane/feature-x".to_owned())
        );

        let gets: Vec<Value> = auth
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(op, _)| op == "conversation.get")
            .map(|(_, payload)| payload.clone())
            .collect();
        assert_eq!(gets.len(), 5, "expected 5 conversation.get calls: {gets:?}");
        for payload in gets {
            assert!(payload.get("include_messages").is_none(), "{payload}");
            assert_eq!(payload["derive_messages"], false, "{payload}");
        }
    }

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn dag_worker_conversation_records_its_bound_coordinator_source() {
        let auth = crate::test_support::TestAuthority::start(7);
        let client = auth.client();
        let project = "/workspace/p1/";
        let binding_key = format!("7:{}", sha256_hex("/workspace/p1".as_bytes()));
        client
            .command(
                "record.put",
                json!({
                    "namespace": tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE,
                    "user_id": 7,
                    "key": binding_key,
                    "value": {"conversationId": "coord-1", "projectPath": "/workspace/p1"},
                })
                .as_object(),
                Some("seed-coordination-binding"),
                None,
            )
            .unwrap();
        let convs = StorageWorkerConversations::new(client);
        let cmd = command("aabbccddeeff00112233445566778899", Some("gpt-5.4"));
        convs
            .ensure_worker_conversation(7, project, "worker-1", &cmd)
            .unwrap();
        let created: Vec<Value> = auth
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(op, _)| op == "conversation.create")
            .map(|(_, payload)| payload.clone())
            .collect();
        assert_eq!(
            created.len(),
            1,
            "expected one conversation.create: {created:?}"
        );
        assert_eq!(
            created[0]["settings"]["_coordinatorSource"],
            json!("coord-1")
        );
        assert_eq!(created[0]["settings"]["projectPath"], json!(project));
        assert_eq!(created[0]["settings"]["dagNodeId"], json!("w1/api"));

        // A project without a binding still creates the Worker; it just carries no source.
        let auth = crate::test_support::TestAuthority::start(7);
        let convs = StorageWorkerConversations::new(auth.client());
        convs
            .ensure_worker_conversation(7, "/workspace/unbound", "worker-2", &cmd)
            .unwrap();
        let created: Vec<Value> = auth
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(op, _)| op == "conversation.create")
            .map(|(_, payload)| payload.clone())
            .collect();
        assert_eq!(created.len(), 1);
        assert!(created[0]["settings"].get("_coordinatorSource").is_none());
    }

    #[test]
    fn worker_checkpoint_and_abort_command_ids_are_content_addressed_and_bounded() {
        assert_eq!(
            MAX_RECEIPT_COMMAND_ID_BYTES,
            tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
        );

        let ckpt1 = json!({
            "namespace": WORKER_CHECKPOINT_NAMESPACE,
            "user_id": 7,
            "key": "u7:conv-1",
            "expected_version": 2,
            "value": {
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "checkpointSha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "recordedAtMs": 1_765_967_755_100i64,
            },
        });
        let ckpt2 = json!({
            "value": {
                "recordedAtMs": 1_765_967_755_100i64,
                "checkpointSha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "turnId": "turn-1",
                "conversationId": "conv-1",
            },
            "expected_version": 2,
            "key": "u7:conv-1",
            "user_id": 7,
            "namespace": WORKER_CHECKPOINT_NAMESPACE,
        });
        let (ret1, id1) = worker_checkpoint_put_command_id(7, "conv-1", "turn-1", 2, ckpt1.clone());
        let (_, id2) = worker_checkpoint_put_command_id(7, "conv-1", "turn-1", 2, ckpt2);
        assert_eq!(ret1, ckpt1);
        assert_eq!(id1, id2, "key insertion order must not change ckpt cmd_id");
        let suffix = id1
            .strip_prefix("dag-ckpt:conv-1:turn-1:2:")
            .expect("short ckpt cmd_id preserves prefix and appends digest");
        assert!(is_lower_hex_of_len(suffix, 16));

        let mut ckpt_err = ckpt1.clone();
        ckpt_err["value"] = json!({
            "conversationId": "conv-1",
            "turnId": "turn-1",
            "checkpointError": "scoped checkpoint failed",
            "recordedAtMs": 1_765_967_755_100i64,
        });
        let (_, id_err) = worker_checkpoint_put_command_id(7, "conv-1", "turn-1", 2, ckpt_err);
        assert_ne!(id1, id_err, "same-version error payload must differ");

        let mut ckpt_ts = ckpt1.clone();
        ckpt_ts["value"]["recordedAtMs"] = json!(1_765_967_755_101i64);
        let (_, id_ts) = worker_checkpoint_put_command_id(7, "conv-1", "turn-1", 2, ckpt_ts);
        assert_ne!(id1, id_ts, "same-version retry recordedAtMs must differ");

        let (_, id_owner) =
            worker_checkpoint_put_command_id(8, "conv-1", "turn-1", 2, ckpt1.clone());
        assert_ne!(id1, id_owner);

        for (conv, turn) in [
            ("c".repeat(250), "turn-1".to_owned()),
            ("conv-1".to_owned(), "t".repeat(250)),
            ("会".repeat(100), "turn-1".to_owned()),
            ("conv\0bad".to_owned(), "turn-1".to_owned()),
            ("conv-1".to_owned(), "turn\tbad".to_owned()),
        ] {
            let (_, fb1) = worker_checkpoint_put_command_id(7, &conv, &turn, 2, ckpt1.clone());
            let (_, fb2) = worker_checkpoint_put_command_id(7, &conv, &turn, 2, ckpt1.clone());
            let mut diff = ckpt1.clone();
            diff["value"]["recordedAtMs"] = json!(999);
            let (_, fb_diff) = worker_checkpoint_put_command_id(7, &conv, &turn, 2, diff);
            assert_eq!(fb1, fb2);
            assert_ne!(fb1, fb_diff);
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let fb_suffix = fb1
                .strip_prefix("dag-ckpt:7:2:")
                .unwrap_or_else(|| panic!("unexpected ckpt fallback {fb1}"));
            assert!(is_lower_hex_of_len(fb_suffix, 64));
        }
        let (_, ckpt_extreme) =
            worker_checkpoint_put_command_id(i64::MIN, &"c".repeat(250), "turn-1", u64::MAX, ckpt1);
        assert!(ckpt_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);

        let proj1 = json!({
            "conversation_id": "conv-1",
            "user_id": 7,
            "turn_id": "turn-1",
            "expected_projection_revision": 4,
            "projection": {"b": 2, "a": 1, "checkpointSha": "aaa"},
            "preserve_activity": true,
        });
        let proj2 = json!({
            "preserve_activity": true,
            "projection": {"checkpointSha": "aaa", "a": 1, "b": 2},
            "expected_projection_revision": 4,
            "turn_id": "turn-1",
            "user_id": 7,
            "conversation_id": "conv-1",
        });
        let (_, pid1) = worker_checkpoint_projection_command_id(7, "turn-1", 4, proj1.clone());
        let (_, pid2) = worker_checkpoint_projection_command_id(7, "turn-1", 4, proj2);
        assert_eq!(pid1, pid2);
        let psuf = pid1
            .strip_prefix("dag-ckpt-proj:turn-1:4:")
            .expect("short proj cmd_id preserves prefix");
        assert!(is_lower_hex_of_len(psuf, 16));
        let mut proj_diff = proj1.clone();
        proj_diff["projection"]["checkpointSha"] = json!("bbb");
        let (_, pid_diff) = worker_checkpoint_projection_command_id(7, "turn-1", 4, proj_diff);
        assert_ne!(pid1, pid_diff);
        let (_, pfb) = worker_checkpoint_projection_command_id(
            i64::MIN,
            &"t".repeat(250),
            u64::MAX,
            proj1.clone(),
        );
        assert!(pfb.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        let pfb_suf = pfb
            .strip_prefix(&format!("dag-ckpt-proj:{}:{}:", i64::MIN, u64::MAX))
            .unwrap_or_else(|| panic!("unexpected proj fallback {pfb}"));
        assert!(is_lower_hex_of_len(pfb_suf, 64));
        let (_, pfb_nul) = worker_checkpoint_projection_command_id(7, "turn\0bad", 4, proj1);
        assert!(pfb_nul.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!pfb_nul.bytes().any(|b| b.is_ascii_control()));

        let now = 1_765_967_755_200i64;
        let cancel1 = json!({
            "task_id": "task-1",
            "user_id": 7,
            "now_ms": now,
            "reason": "directive_revoked",
        });
        let cancel2 = json!({
            "reason": "directive_revoked",
            "now_ms": now,
            "user_id": 7,
            "task_id": "task-1",
        });
        let (_, cid1) = dag_abort_cancel_command_id(7, "task-1", now, cancel1.clone());
        let (_, cid2) = dag_abort_cancel_command_id(7, "task-1", now, cancel2);
        assert_eq!(cid1, cid2);
        let csuf = cid1
            .strip_prefix("dag-abort-cancel:7:task-1:1765967755200:")
            .expect("short abort-cancel cmd_id preserves prefix");
        assert!(is_lower_hex_of_len(csuf, 16));
        let mut cancel_diff = cancel1.clone();
        cancel_diff["reason"] = json!("worker_stalled");
        let (_, cid_diff) = dag_abort_cancel_command_id(7, "task-1", now, cancel_diff);
        assert_ne!(cid1, cid_diff);
        let (_, cfb) =
            dag_abort_cancel_command_id(i64::MIN, &"t".repeat(250), i64::MIN, cancel1.clone());
        assert!(cfb.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        let cfb_suf = cfb
            .strip_prefix(&format!("dag-abort-cancel:{}:{}:", i64::MIN, i64::MIN))
            .unwrap_or_else(|| panic!("unexpected abort-cancel fallback {cfb}"));
        assert!(is_lower_hex_of_len(cfb_suf, 64));
        let (_, cfb_nul) = dag_abort_cancel_command_id(7, "task\0bad", now, cancel1);
        assert!(cfb_nul.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!cfb_nul.bytes().any(|b| b.is_ascii_control()));
    }
}
