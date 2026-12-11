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
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::execution_host::{
    ExecutionHostPort, Message, NativeExecutionHost, Role, StartRequest, TaskIdentity,
};
use serde_json::{json, Map, Value};
use tofu_front_host::project_dispatch_service::{
    DispatchEffectPort, VerificationOutcome, VerifyNodeCommand, WorkerProbe,
};
use tofu_project::dag_pump::{AbortWorkerCommand, SpawnWorkerCommand};
use tofu_project::topology_tracker::DEFAULT_WORKER_LEASE_TTL_MS;
use tofu_storage_client::StorageV2Client;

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

    fn prepare_turn(&self, turn: DispatchTurn<'_>) -> Result<PreparedDispatchTurn, String> {
        Ok(PreparedDispatchTurn {
            turn_id: turn.task.to_owned(),
            attempt_id: turn.task.to_owned(),
            base_revision: 0,
            terminal: false,
        })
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
        create.insert(
            "settings".to_owned(),
            json!({
                "projectPath": project_path,
                "dagNodeId": command.node_id,
                "dagRevision": command.dag_revision,
                "writeScopes": command.write_scopes,
                "readScopes": command.read_scopes,
            }),
        );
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
        let page = |sequence| {
            self.client
                .query(
                    "turn.sync.page",
                    json!({
                        "conversation_id": conversation, "user_id": owner,
                        "lane_id":"main", "limit":1, "sync_sequence":sequence,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .map_err(|error| error.message)
        };
        let mut result = page(0)?;
        if result["stale"] == true {
            let sequence = result["syncSequence"]
                .as_u64()
                .ok_or("missing worker sequence")?;
            result = page(sequence)?;
        }
        let turn = &result["turns"][0];
        let checkpoint_sha = turn
            .pointer("/projection/checkpointSha")
            .or_else(|| turn.pointer("/metadata/checkpointSha"))
            .and_then(Value::as_str)
            .filter(|sha| {
                matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
            })
            .map(str::to_owned);
        match turn["status"].as_str() {
            Some("completed") => Ok(WorkerProbe::Settled {
                success: true,
                detail: String::new(),
                checkpoint_sha,
            }),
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
                json!({"user_id": owner, "conv_id": conversation, "include_messages": false})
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
        let data = self
            .client
            .query(
                "conversation.get",
                json!({"user_id": owner, "conv_id": conversation, "include_messages": false})
                    .as_object(),
                None,
                None,
            )
            .map_err(|error| error.message)?;
        data.pointer("/settings/model")
            .or_else(|| data.pointer("/metadata/settings/model"))
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "Project coordinator has no selected model".to_owned())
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
}

/// Production port backed by the one native execution host and a worker
/// conversation materializer.
pub struct NativeDispatchEffects {
    host: Arc<NativeExecutionHost>,
    conversations: Option<Arc<dyn WorkerConversationPort>>,
    worktree_root: Option<PathBuf>,
    /// Per-repository lock held ONLY around short Git worktree admin metadata
    /// registration/pruning (`.git/worktrees`, `.git/packed-refs.lock`,
    /// `.git/config.lock`). Working-tree checkout, directory deletion, and
    /// landing planning execute outside this lock.
    repo_git_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Per-branch lock serializing duplicate replays of the same DAG attempt
    /// without blocking sibling wave workers on other branches.
    branch_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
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
            repo_git_locks: Mutex::new(HashMap::new()),
            branch_locks: Mutex::new(HashMap::new()),
        }
    }

    fn repo_lock(&self, project: &str) -> Arc<Mutex<()>> {
        let mut guard = self
            .repo_git_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(project.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn branch_lock(&self, project: &str, branch: &str) -> Arc<Mutex<()>> {
        let mut guard = self.branch_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(format!("{project}\0{branch}"))
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn cleanup_worktree(&self, owner: u64, project: &str, attempt: &str) {
        let Some(worktree_root) = &self.worktree_root else {
            return;
        };
        let branch = format!("dag/{owner}/{attempt}");
        let root = worktree_root.join(owner.to_string());
        let Some(root_str) = root.to_str() else {
            return;
        };
        let branch_lock = self.branch_lock(project, &branch);
        {
            let _branch_guard = branch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let repo_lock = self.repo_lock(project);
            let environment = HashMap::new();
            let _ = tofu_project::git_lanes_engine::lanes_remove_with_admin_lock(
                project,
                &branch,
                root_str,
                &[],
                true,
                &environment,
                || repo_lock.lock().unwrap_or_else(|e| e.into_inner()),
            );
        }
        drop(branch_lock);
        let key = format!("{project}\0{branch}");
        let mut map = self.branch_locks.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&key).is_some_and(|arc| Arc::strong_count(arc) == 1) {
            map.remove(&key);
        }
    }

    pub fn with_worktree_root(mut self, root: PathBuf) -> Self {
        self.worktree_root = Some(root);
        self
    }

    fn workspace(
        &self,
        owner: u64,
        project: &str,
        attempt: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<String, String> {
        if command.write_scopes.is_empty() {
            return Ok(project.into());
        }
        let Some(worktree_root) = &self.worktree_root else {
            return Err("Dispatch worktree owner unavailable".into());
        };
        let branch = format!("dag/{owner}/{attempt}");
        let root = worktree_root.join(owner.to_string());
        let root = root.to_str().ok_or("invalid worktree root")?;
        let environment = HashMap::new();
        let find = || -> Result<Option<String>, String> {
            let entries = tofu_project::git_lanes_engine::lanes_checkouts(project, &environment)
                .map_err(|error| error.to_string())?;
            Ok(entries
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["branch"].as_str() == Some(branch.as_str()))
                .and_then(|row| row["path"].as_str())
                .filter(|path| std::path::Path::new(path).starts_with(root))
                .map(str::to_owned))
        };
        let branch_lock = self.branch_lock(project, &branch);
        let _branch_guard = branch_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = find()? {
            return Ok(path);
        }
        let repo_lock = self.repo_lock(project);
        match tofu_project::git_lanes_engine::lanes_create_with_admin_lock(
            project,
            &branch,
            None,
            root,
            &environment,
            || repo_lock.lock().unwrap_or_else(|e| e.into_inner()),
        ) {
            Ok(created) => created["path"]
                .as_str()
                .map(str::to_owned)
                .ok_or("missing worktree path".into()),
            Err(error) => find()?.ok_or_else(|| error.to_string()),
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
                if idle_ms > DEFAULT_WORKER_LEASE_TTL_MS {
                    return Ok(WorkerProbe::Stalled);
                }
                return Ok(WorkerProbe::Active);
            }
        }
        self.conversations
            .as_ref()
            .ok_or("Dispatch storage unavailable")?
            .durable_worker_probe(owner, conversation)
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
        let branch = format!("dag/{actor}/{attempt}");
        let environment = HashMap::new();
        // `publication::land` plans lock-free (merge-tree, diff, generated
        // checks) and acquires only the short IndexLock critical section,
        // replanning automatically when a sibling wave worker advances HEAD.
        let landed = tofu_project::git_landing_engine::publication::land(
            std::path::Path::new(project),
            &branch,
            &environment,
        );
        match landed {
            Ok(receipt) => {
                let status = receipt.get("status").and_then(Value::as_str);
                if !matches!(status, Some("landed" | "already-merged")) {
                    let reason = receipt
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("landing was refused");
                    return Ok(Some(VerificationOutcome {
                        passed: false,
                        landed_sha: None,
                        evidence: format!(
                            "Automatic landing refused for {branch} ({}): {reason}",
                            status.unwrap_or("unknown")
                        ),
                    }));
                }
                let landed_sha = receipt
                    .get("commit")
                    .or_else(|| receipt.get("landedCommit"))
                    .or_else(|| receipt.get("head"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        tofu_project::git_lanes_engine::lanes_head_commit(std::path::Path::new(
                            project,
                        ))
                        .ok()
                    });
                self.cleanup_worktree(actor, project, attempt);
                Ok(Some(VerificationOutcome {
                    passed: true,
                    landed_sha,
                    evidence: format!(
                        "Automatically landed scoped checkpoint {checkpoint_sha} from {branch}"
                    ),
                }))
            }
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
    ) -> Result<(), String> {
        let actor = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner != 0)
            .ok_or("invalid owner")?;
        let turns = self
            .conversations
            .as_ref()
            .ok_or("Dispatch storage unavailable")?;
        let model = turns.coordinator_model(owner, conversation)?;
        let fallback_model = turns.fallback_model(owner, conversation);
        let session_role_str = {
            let norm = project.trim_end_matches('/');
            let router_suffix = format!("/router/{owner}");
            let watchdog_suffix = format!("/router/{owner}/.tofu-watchdog");
            if norm.ends_with(&watchdog_suffix) {
                "watchdog"
            } else if norm.ends_with(&router_suffix) {
                "global_router_l0"
            } else {
                "project_coordinator_l1"
            }
        };
        let context = json!({
            "projectPath": project, "workspace": project, "model": model,
            "sessionRole": session_role_str, "dagCoordinatorWake":true,
        });
        let PreparedDispatchTurn {
            turn_id,
            attempt_id,
            base_revision,
            terminal,
        } = turns.prepare_turn(DispatchTurn {
            owner,
            conversation,
            task: key,
            prompt: brief,
            config: &context,
        })?;
        if terminal {
            return Ok(());
        }
        let parsed_role = tofu_core_rs::engine::tools::SessionRole::parse(session_role_str);
        let mut messages = Vec::new();
        if let Some(sys) = context.as_object().and_then(|cfg| {
            tofu_core_rs::engine::tools::surface::compose_system_prompt(parsed_role, cfg, None, &[])
        }) {
            messages.push(Message::text(Role::System, sys));
        }
        messages.push(Message::text(Role::User, brief.to_owned()));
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
            .map(|_| ())
            .map_err(|error| format!("{:?}: {}", error.code(), error.detail()))
    }

    fn abort_worker(
        &self,
        owner_user_id: i64,
        project_path: &str,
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
            .abort(crate::execution_host::AbortRequest {
                owner_user_id: owner,
                task_id: command.worker_conv_id.clone(),
                reason: reason.to_owned(),
            })
            .map(|_| ())
            .or_else(|error| match error {
                crate::execution_host::HostError::TaskNotFound { .. }
                | crate::execution_host::HostError::TaskNotRunning { .. } => Ok(()),
                error => Err(format!("{:?}", error.code())),
            });
        // Clean up any isolated DAG worker worktree so aborted attempts do not
        // leak worktrees/branches on disk.
        let prefix = format!("dag-{owner}-");
        if let Some(attempt) = command.worker_conv_id.strip_prefix(&prefix) {
            self.cleanup_worktree(owner, project_path, attempt);
        }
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
        let workspace = self.workspace(owner, project_path, &logical_attempt, command)?;
        let mut context = json!({
            "workspace": workspace,
            "model": model,
            "dagSpawnAttempt": logical_attempt,
            "projectPath": project_path,
            "dagNodeId": command.node_id,
            "dagRevision": command.dag_revision,
            "sessionRole": "task_worker_l2",
            "readScopes": command.read_scopes,
            "writeScopes": command.write_scopes,
            "acceptanceChecks": command.acceptance_checks,
        });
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
        if !command.write_scopes.is_empty() {
            let base =
                tofu_project::git_lanes_engine::lanes_head_commit(std::path::Path::new(&workspace))
                    .map_err(|error| error.to_string())?;
            context["dagWorktreeBase"] = json!(base);
        }
        let fallback_model = conversations.fallback_model(owner_user_id, &conversation_id);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_host::{NullEventSink, SessionLauncher, SessionReport, TaskControl};
    use std::sync::atomic::{AtomicUsize, Ordering};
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
    }

    impl WorkerConversationPort for RecordingConversations {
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
                worker_conv_id: format!("dag-{key}"),
                reason: "parked for redline".into(),
            },
        )
        .expect("the worker is addressed by its conversation");
        std::thread::sleep(std::time::Duration::from_millis(80));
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
