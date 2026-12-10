//! Storage-backed Project Coordinator, Delegated Worker, Conversation Control,
//! and Project Mailbox tools executed directly in-process by `ProductionToolPort`.
//!
//! Shared by both `tofu-engine serve` and `tofu-server`'s `NativeExecutionHost`
//! so human turns and coordinator wakes operate on identical durable records.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_storage_client::StorageV2Client;

use super::storage_tools::{format_utc_iso8601, storage_err_run, StorageToolContext};
use super::tool_role_policy::SessionRole;
use crate::engine::cancel::CancelToken;
use crate::engine::resident::ActiveTurnRegistry;
use crate::engine::types::ToolRun;

pub const COORDINATION_BINDING_NAMESPACE: &str = "project.coordination.binding.v1";
pub const WORKER_ASSIGNMENT_NAMESPACE: &str = "project.worker.assignment.v1";
pub const PROJECT_MAILBOX_NAMESPACE: &str = "project.mailbox.v1";
pub const QUESTIONS_NAMESPACE: &str = "router.proactive.questions.v1";
pub const DELEGATED_WORKER_SCOPE_KEY: &str = "_delegatedWorkerScope";

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000)
}

pub(super) fn now_iso() -> String {
    format_utc_iso8601((now_unix_ms() / 1000) as i64)
}

pub(super) fn sha256_hex(input: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn short_id(prefix: &str, seed: &str) -> String {
    let hex = sha256_hex(seed.as_bytes());
    format!("{prefix}-{}", &hex[..12])
}

pub(super) fn normalize_project_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = Path::new(trimmed);
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon.to_string_lossy().into_owned();
    }
    trimmed.trim_end_matches('/').to_owned()
}

pub(super) fn binding_key(owner: u64, project_path: &str) -> String {
    let norm = normalize_project_path(project_path);
    format!("{owner}:{}", sha256_hex(norm.as_bytes()))
}

pub(super) fn router_home_path(data_root: &Path, owner: u64) -> String {
    normalize_project_path(
        &data_root
            .join("router")
            .join(owner.to_string())
            .to_string_lossy(),
    )
}

pub(super) fn watchdog_home_path(data_root: &Path, owner: u64) -> String {
    normalize_project_path(
        &data_root
            .join("router")
            .join(owner.to_string())
            .join(".tofu-watchdog")
            .to_string_lossy(),
    )
}

pub(super) fn record_get(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    key: &str,
) -> Result<Value, String> {
    let payload = json!({
        "namespace": namespace,
        "key": key,
        "user_id": owner,
    });
    client
        .query("record.get", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())
}

pub(super) fn record_list(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    prefix: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let mut payload = json!({
        "namespace": namespace,
        "user_id": owner,
        "limit": limit,
    });
    if let Some(p) = prefix.filter(|s| !s.is_empty()) {
        payload["prefix"] = Value::String(p.to_owned());
    }
    let raw = client
        .query("record.list", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())?;
    Ok(match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("records")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    })
}

pub(super) fn record_put(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    key: &str,
    value: Value,
    expected_version: Option<u64>,
    cmd_id: &str,
) -> Result<Value, String> {
    let mut payload = json!({
        "namespace": namespace,
        "key": key,
        "user_id": owner,
        "value": value,
    });
    if let Some(ver) = expected_version {
        payload["expected_version"] = json!(ver);
    }
    client
        .command("record.put", payload.as_object(), Some(cmd_id), None)
        .map_err(|e| e.diagnostic())
}

pub(super) fn read_conversation_doc(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    include_messages: bool,
) -> Result<Value, String> {
    let payload = json!({
        "conv_id": conv_id,
        "user_id": owner,
        "include_messages": include_messages,
    });
    client
        .query("conversation.get", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())
}

pub(super) fn resolve_conversation_model(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    fallback_conv_id: Option<&str>,
    data_root: Option<&Path>,
) -> Option<String> {
    let extract = |doc: &Value, keys: &[&str]| -> Option<String> {
        let settings = doc
            .get("settings")
            .or_else(|| doc.get("metadata").and_then(|m| m.get("settings")))
            .and_then(Value::as_object)?;
        for key in keys {
            if let Some(m) = settings
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(m.to_owned());
            }
        }
        None
    };
    if let Ok(doc) = read_conversation_doc(client, owner, conv_id, false) {
        if let Some(m) = extract(&doc, &["model"]) {
            return Some(m);
        }
    }
    if let Some(parent) = fallback_conv_id {
        if let Ok(doc) = read_conversation_doc(client, owner, parent, false) {
            if let Some(m) = extract(&doc, &["workerModel", "model"]) {
                return Some(m);
            }
        }
    }
    if let Some(root) = data_root {
        let home = router_home_path(root, owner);
        if let Ok(row) = record_get(
            client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &home),
        ) {
            if let Some(router_conv) = row["value"]["conversationId"].as_str() {
                if let Ok(doc) = read_conversation_doc(client, owner, router_conv, false) {
                    if let Some(m) = extract(&doc, &["workerModel", "model"]) {
                        return Some(m);
                    }
                }
            }
        }
    }
    None
}

/// Enqueue a live durable Turn + Worker job via `turn.create_pair`.
#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_live_turn(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    text: &str,
    config: Map<String, Value>,
    conversation_defaults: Option<Value>,
    require_new_conversation: bool,
    require_lane_idle: bool,
    cmd_id: &str,
) -> Result<Value, String> {
    let now_ms = now_unix_ms();
    let mut payload = Map::new();
    payload.insert("conversation_id".into(), json!(conv_id));
    payload.insert("user_id".into(), json!(owner));
    payload.insert("command_id".into(), json!(cmd_id));
    payload.insert("lane_id".into(), json!("main"));
    payload.insert("actor".into(), json!("assistant"));
    payload.insert("kind".into(), json!("reply"));
    payload.insert("input_actor".into(), json!("human"));
    payload.insert("input_kind".into(), json!("input"));
    payload.insert("dispatch_worker".into(), json!(true));
    payload.insert(
        "require_new_conversation".into(),
        json!(require_new_conversation),
    );
    payload.insert("require_lane_idle".into(), json!(require_lane_idle));
    payload.insert("reject_if_human_queued".into(), json!(false));
    payload.insert(
        "input_projection".into(),
        json!({
            "role": "user",
            "content": text,
            "timestamp": now_ms,
            "_msgId": cmd_id,
        }),
    );
    if let Some(defaults) = conversation_defaults {
        payload.insert("conversation_defaults".into(), defaults);
    }
    payload.insert("config".into(), Value::Object(config));
    client
        .command("turn.create_pair", Some(&payload), Some(cmd_id), None)
        .map_err(|e| e.diagnostic())
}

fn git_output(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git spawn failed: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Err(if stderr.is_empty() { stdout } else { stderr })
    }
}

fn is_git_repo(dir: &Path) -> bool {
    git_output(dir, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|s| s.eq_ignore_ascii_case("true"))
}

fn prepare_worker_workspace(
    project_path: &Path,
    data_root: Option<&Path>,
    assignment_id: &str,
    use_worktree: bool,
) -> (PathBuf, Option<String>, Option<String>) {
    if !use_worktree || !is_git_repo(project_path) {
        return (project_path.to_path_buf(), None, None);
    }
    let Ok(base_sha) = git_output(project_path, &["rev-parse", "HEAD"]) else {
        return (project_path.to_path_buf(), None, None);
    };
    let worktree_parent = data_root
        .map(|r| r.join("worktrees"))
        .unwrap_or_else(|| std::env::temp_dir().join("tofu-worktrees"));
    if std::fs::create_dir_all(&worktree_parent).is_err() {
        return (project_path.to_path_buf(), None, Some(base_sha));
    }
    let worktree_dir = worktree_parent.join(assignment_id);
    let branch = format!("worker/{assignment_id}");
    if worktree_dir.exists() {
        return (worktree_dir, Some(branch), Some(base_sha));
    }
    let wt_str = worktree_dir.to_string_lossy().into_owned();
    match git_output(
        project_path,
        &["worktree", "add", &wt_str, "-b", &branch, "HEAD"],
    ) {
        Ok(_) => {
            // Bridge ignored dependency directories (`node_modules`, `.venv`, `.pnpm-store`)
            // via the single shared `tofu-project` helper so worker worktrees stay hot.
            tofu_project::git_lanes_engine::bridge_worktree_dependencies(
                project_path,
                &worktree_dir,
            );
            (worktree_dir, Some(branch), Some(base_sha))
        }
        Err(_) => (project_path.to_path_buf(), None, Some(base_sha)),
    }
}

pub(super) struct CoordinationContext<'a> {
    pub storage: &'a StorageToolContext<'a>,
    pub workspace: &'a Path,
    pub data_root: Option<&'a Path>,
    pub role: SessionRole,
    pub registry: Option<&'a ActiveTurnRegistry>,
    pub bound_project_path: Option<&'a str>,
}

fn effective_project_path(cc: &CoordinationContext<'_>, args: &Value) -> String {
    args.get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cc.bound_project_path
                .map(normalize_project_path)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| normalize_project_path(&cc.workspace.to_string_lossy()))
}

/// `delegate_project_work`: create an isolated Worker conversation + durable
/// assignment + live `worker_job` that executes with full coding tools and
/// wakes the calling Coordinator on settlement.
pub(super) fn tool_delegate_project_work(
    cc: &CoordinationContext<'_>,
    args: &Value,
    _cancel: &CancelToken,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role == SessionRole::Watchdog || cc.role == SessionRole::TaskWorkerL2 {
        return ToolRun::RefusedBeforeEntry {
            reason: format!("{:?} is not permitted to delegate project work", cc.role),
        };
    }
    let Some(objective) = args
        .get("objective")
        .or_else(|| args.get("brief"))
        .or_else(|| args.get("instruction"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: delegate_project_work requires a non-empty `objective`".into(),
            is_error: true,
        };
    };

    let project_path = effective_project_path(cc, args);
    let project_dir = PathBuf::from(&project_path);
    if !project_dir.is_dir() {
        if let Some(root) = cc.data_root {
            if project_dir.starts_with(root) {
                let _ = std::fs::create_dir_all(&project_dir);
            }
        }
    }
    if !project_dir.is_dir() {
        return ToolRun::Finished {
            output: format!(
                "Error: project_path does not exist or is not a directory: {project_path}"
            ),
            is_error: true,
        };
    }

    let idempotency = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let seed = match idempotency {
        Some(key) => format!(
            "assign:{}:{}:{key}",
            cc.storage.owner_user_id, cc.storage.conversation_id
        ),
        None => format!(
            "assign:{}:{}:{}:{}",
            cc.storage.owner_user_id,
            cc.storage.conversation_id,
            cc.storage.call_id,
            now_unix_ms()
        ),
    };
    let assignment_id = short_id("asgn", &seed);
    let worker_conv_id = format!("worker-{}", &sha256_hex(assignment_id.as_bytes())[..16]);

    // Idempotency replay check: if this exact assignment already exists, return it.
    if idempotency.is_some() {
        if let Ok(existing) = record_get(
            cc.storage.client,
            cc.storage.owner_user_id,
            WORKER_ASSIGNMENT_NAMESPACE,
            &assignment_id,
        ) {
            if existing.get("value").is_some_and(Value::is_object) {
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "replayed": true,
                        "assignment": existing["value"],
                    })
                    .to_string(),
                    is_error: false,
                };
            }
        }
    }

    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let snippet: String = objective.chars().take(60).collect();
            format!("Worker: {snippet}")
        });
    let role_label = args
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("implementer");
    let tier = args
        .get("tier")
        .and_then(Value::as_str)
        .unwrap_or("standard");
    let read_only = args
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let use_worktree = args
        .get("use_worktree")
        .and_then(Value::as_bool)
        .unwrap_or(!read_only);

    let (worker_workspace, branch, base_sha) =
        prepare_worker_workspace(&project_dir, cc.data_root, &assignment_id, use_worktree);
    let worker_workspace_str = normalize_project_path(&worker_workspace.to_string_lossy());

    let explicit_model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut worker_model = explicit_model
        .clone()
        .or_else(|| {
            resolve_conversation_model(
                cc.storage.client,
                cc.storage.owner_user_id,
                cc.storage.conversation_id,
                Some(cc.storage.conversation_id),
                cc.data_root,
            )
        })
        .unwrap_or_else(|| "default".to_owned());

    // External ACP worker: honored only when the parent conversation's own
    // settings selected it (`workerRuntime`), so a lead model cannot widen
    // execution authority to a vendor runtime on its own argument alone.
    const OPENCODE_SELECTION: &str = r#"{"runtime":"opencode_acp","subscription":"opencode"}"#;
    let opencode_selection: Value = serde_json::from_str(OPENCODE_SELECTION).unwrap();
    let runtime_arg = args
        .get("runtime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let settings_runtime = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    )
    .ok()
    .and_then(|doc| {
        doc.get("settings")
            .and_then(Value::as_object)
            .and_then(|settings| settings.get("workerRuntime").cloned())
    });
    let settings_opencode = settings_runtime.as_ref() == Some(&opencode_selection);
    let use_opencode = match runtime_arg {
        Some("opencode_acp") => true,
        Some(other) => {
            return ToolRun::Finished {
                output: format!("Error: unsupported worker runtime `{other}`"),
                is_error: true,
            };
        }
        None => settings_opencode,
    };
    if use_opencode {
        if !settings_opencode {
            return ToolRun::Finished {
                output: "Error: OpenCode worker runtime is not configured for this conversation (set workerRuntime to {\"runtime\":\"opencode_acp\",\"subscription\":\"opencode\"} in conversation settings first)".into(),
                is_error: true,
            };
        }
        if read_only {
            return ToolRun::Finished {
                output: "Error: read-only workers cannot run on OpenCode ACP yet".into(),
                is_error: true,
            };
        }
        let chosen = explicit_model.or_else(|| {
            cc.data_root.and_then(|root| {
                let path = root
                    .join("runtime-catalog-cache")
                    .join(format!("opencode_u{}.json", cc.storage.owner_user_id));
                let doc: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
                doc["models"]
                    .as_array()?
                    .iter()
                    .find(|row| row["free"].as_bool() == Some(true))
                    .and_then(|row| row["id"].as_str().map(str::to_owned))
            })
        });
        let Some(chosen) = chosen else {
            return ToolRun::Finished {
                output: "Error: no OpenCode model supplied and no free model in the runtime catalog cache; open Settings → Subscription Login → OpenCode to probe the catalog first".into(),
                is_error: true,
            };
        };
        if !chosen.starts_with("opencode/") && !chosen.starts_with("opencode-go/") {
            return ToolRun::Finished {
                output: format!(
                    "Error: OpenCode worker model must be an opencode/* or opencode-go/* catalog id, got `{chosen}`"
                ),
                is_error: true,
            };
        }
        worker_model = chosen;
    }

    let acceptance = args
        .get("acceptance_criteria")
        .or_else(|| args.get("acceptance"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let context_note = args
        .get("context")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut prompt =
        format!("# Delegated Assignment ({assignment_id})\n\n## Objective\n{objective}");
    if let Some(ctx_text) = context_note {
        prompt.push_str(&format!("\n\n## Context\n{ctx_text}"));
    }
    if let Some(acc) = acceptance {
        prompt.push_str(&format!("\n\n## Acceptance & Verification\n{acc}"));
    }
    prompt.push_str(&format!(
        "\n\n## Workspace\n- Working directory: `{worker_workspace_str}`\n- Canonical project: `{project_path}`"
    ));
    if let Some(ref b) = branch {
        prompt.push_str(&format!("\n- Isolated git branch: `{b}`"));
    }

    let now_ms = now_unix_ms();
    let scope = json!({
        "owner": cc.storage.owner_user_id,
        "assignmentId": assignment_id,
        "parentConversationId": cc.storage.conversation_id,
        "parentTaskId": cc.storage.task_id,
        "projectPath": project_path,
        "workspace": worker_workspace_str,
        "branch": branch,
        "baseCommit": base_sha,
        "title": title,
        "role": role_label,
        "readOnly": read_only,
        "createdAtMs": now_ms,
    });

    let mut worker_cfg = Map::new();
    worker_cfg.insert("model".into(), json!(worker_model));
    if use_opencode {
        worker_cfg.insert("externalRuntime".into(), opencode_selection.clone());
    }
    worker_cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    worker_cfg.insert("projectPath".into(), json!(worker_workspace_str));
    worker_cfg.insert("workspace".into(), json!(worker_workspace_str));
    worker_cfg.insert("canonicalProjectPath".into(), json!(project_path));
    worker_cfg.insert("codeExecEnabled".into(), json!(!read_only));
    worker_cfg.insert("workerReadOnly".into(), json!(read_only));
    worker_cfg.insert(DELEGATED_WORKER_SCOPE_KEY.into(), scope.clone());

    let mut defaults_settings = json!({
        "model": worker_model,
        "projectPath": worker_workspace_str,
        "canonicalProjectPath": project_path,
        "sessionRole": "task_worker_l2",
        "workerAssignmentId": assignment_id,
        "parentConversationId": cc.storage.conversation_id,
    });
    if use_opencode {
        defaults_settings["externalRuntime"] = opencode_selection.clone();
    }
    let defaults = json!({
        "title": title,
        "createdAt": now_ms,
        "settings": defaults_settings,
    });

    let turn_cmd = cc.storage.cmd_id(&format!("delegate-turn:{assignment_id}"));
    let created = match enqueue_live_turn(
        cc.storage.client,
        cc.storage.owner_user_id,
        &worker_conv_id,
        &prompt,
        worker_cfg,
        Some(defaults),
        true,
        false,
        &turn_cmd,
    ) {
        Ok(res) => res,
        Err(err) => {
            return ToolRun::Finished {
                output: format!(
                    "Error dispatching delegated worker (op=turn.create_pair \
                     assignment={assignment_id} worker={worker_conv_id} \
                     parent={parent}): {err}",
                    parent = cc.storage.conversation_id,
                ),
                is_error: true,
            };
        }
    };

    let attempt_id = created["attempt"]["attemptId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let turn_id = created["turn"]["turnId"]
        .as_str()
        .or_else(|| created["outputTurn"]["turnId"].as_str())
        .unwrap_or("")
        .to_owned();
    let task_id = created["attempt"]["taskId"]
        .as_str()
        .unwrap_or("")
        .to_owned();

    let assignment_doc = json!({
        "assignment_id": assignment_id,
        "worker_conversation_id": worker_conv_id,
        "parent_conversation_id": cc.storage.conversation_id,
        "project_path": project_path,
        "workspace": worker_workspace_str,
        "branch": branch,
        "base_commit": base_sha,
        "title": title,
        "objective": objective,
        "acceptance_criteria": acceptance,
        "role": role_label,
        "tier": tier,
        "model": worker_model,
        "runtime": if use_opencode { "opencode_acp" } else { "tofu" },
        "external_runtime": if use_opencode { opencode_selection.clone() } else { Value::Null },
        "read_only": read_only,
        "status": "running",
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "task_id": task_id,
        "created_at": now_iso(),
        "updated_at": now_iso(),
        "created_at_ms": now_ms,
    });
    let put_cmd = cc.storage.cmd_id(&format!("delegate-rec:{assignment_id}"));
    if let Err(err) = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_id,
        assignment_doc.clone(),
        None,
        &put_cmd,
    ) {
        return ToolRun::Finished {
            output: format!(
                "Worker enqueued (op=record.put assignment={assignment_id} \
                 worker={worker_conv_id} parent={parent}) but assignment record failed: {err}",
                parent = cc.storage.conversation_id,
            ),
            is_error: true,
        };
    }

    let mut tool_output = json!({
        "ok": true,
        "assignment_id": assignment_id,
        "worker_conversation_id": worker_conv_id,
        "workspace": worker_workspace_str,
        "branch": branch,
        "model": worker_model,
        "status": "running",
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "task_id": task_id,
        "note": "Worker is executing asynchronously with full workspace/shell tools and will automatically wake you upon completion; you may also check status via poll or get_project_workers."
    });
    if use_opencode {
        tool_output["runtime"] = json!("opencode_acp");
    }
    ToolRun::Finished {
        output: tool_output.to_string(),
        is_error: false,
    }
}

/// Called by `execute_job.rs` after a delegated Worker (`_delegatedWorkerScope`)
/// commits its terminal Turn state. Updates the durable assignment record and
/// automatically enqueues a completion wake Turn on the parent Coordinator.
pub fn settle_delegated_worker_turn(
    client: &StorageV2Client,
    owner: u64,
    worker_conv_id: &str,
    scope: &Value,
    terminal_status: &str,
    final_content: &str,
    error_detail: Option<&str>,
    data_root: &Path,
) {
    let Some(assignment_id) = scope["assignmentId"].as_str() else {
        return;
    };
    let Some(parent_conv_id) = scope["parentConversationId"].as_str() else {
        return;
    };
    let workspace = scope["workspace"].as_str().unwrap_or("");
    let branch = scope["branch"].as_str();
    let base_commit = scope["baseCommit"].as_str();
    let title = scope["title"].as_str().unwrap_or(assignment_id);

    let head_sha = (!workspace.is_empty())
        .then(|| git_output(Path::new(workspace), &["rev-parse", "HEAD"]).ok())
        .flatten();
    let diff_stat = match (workspace.is_empty(), base_commit) {
        (false, Some(base)) => {
            git_output(Path::new(workspace), &["diff", "--stat", base, "HEAD"]).ok()
        }
        (false, None) => git_output(Path::new(workspace), &["status", "--short"]).ok(),
        _ => None,
    };

    let mapped_status = match terminal_status {
        "done" | "completed" => "completed",
        "aborted" | "cancelled" => "cancelled",
        _ => "failed",
    };

    if let Ok(existing) = record_get(client, owner, WORKER_ASSIGNMENT_NAMESPACE, assignment_id) {
        let mut doc = existing
            .get("value")
            .cloned()
            .unwrap_or_else(|| json!({"assignment_id": assignment_id}));
        let version = existing.get("version").and_then(Value::as_u64);
        if let Some(obj) = doc.as_object_mut() {
            obj.insert("status".into(), json!(mapped_status));
            obj.insert("updated_at".into(), json!(now_iso()));
            obj.insert("completed_at".into(), json!(now_iso()));
            obj.insert("head_commit".into(), json!(head_sha));
            obj.insert("diff_stat".into(), json!(diff_stat));
            let summary: String = final_content.chars().take(4000).collect();
            obj.insert("final_answer".into(), json!(summary));
            if let Some(err) = error_detail {
                obj.insert("error_detail".into(), json!(err));
            }
        }
        let cmd = format!("worker-settle:{assignment_id}:{}", now_unix_ms());
        let _ = record_put(
            client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            assignment_id,
            doc,
            version,
            &cmd,
        );
    }

    // Build parent Coordinator wake turn carrying the Worker's evidence.
    let parent_model =
        resolve_conversation_model(client, owner, parent_conv_id, None, Some(data_root))
            .unwrap_or_else(|| "default".to_owned());
    let parent_doc = read_conversation_doc(client, owner, parent_conv_id, false).ok();
    let parent_project = parent_doc
        .as_ref()
        .and_then(|d| {
            d.get("settings")
                .or_else(|| d.get("metadata").and_then(|m| m.get("settings")))
        })
        .and_then(|s| s.get("projectPath"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .unwrap_or_else(|| scope["projectPath"].as_str().unwrap_or("").to_owned());

    let role = if parent_project == router_home_path(data_root, owner) {
        "global_router_l0"
    } else if parent_project == watchdog_home_path(data_root, owner) {
        "watchdog"
    } else {
        "project_coordinator_l1"
    };

    let mut wake_cfg = Map::new();
    wake_cfg.insert("model".into(), json!(parent_model));
    wake_cfg.insert("sessionRole".into(), json!(role));
    if !parent_project.is_empty() {
        wake_cfg.insert("projectPath".into(), json!(parent_project));
        wake_cfg.insert("workspace".into(), json!(parent_project));
        if let Ok(binding_row) = record_get(
            client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &parent_project),
        ) {
            if let Some(rev) = binding_row.get("version").and_then(Value::as_u64) {
                wake_cfg.insert(
                    tofu_contracts::coordinator_report::ATTEMPT_SCOPE.into(),
                    json!({
                        "owner": owner,
                        "projectPath": parent_project,
                        "coordinatorId": parent_conv_id,
                        "bindingRevision": rev,
                    }),
                );
            }
        }
    }

    let excerpt: String = final_content.chars().take(3000).collect();
    let mut notice = format!(
        "[Worker Settlement Notice · assignment_id={assignment_id} · worker={worker_conv_id} · status={mapped_status}]\n\
         Title: {title}\n\
         Workspace: {workspace}"
    );
    if let Some(b) = branch {
        notice.push_str(&format!("\nBranch: {b}"));
    }
    if let Some(ref sha) = head_sha {
        notice.push_str(&format!("\nHEAD commit: {sha}"));
    }
    if let Some(ref ds) = diff_stat {
        if !ds.is_empty() {
            notice.push_str(&format!("\nDiff stat:\n{ds}"));
        }
    }
    if let Some(err) = error_detail {
        notice.push_str(&format!("\nError: {err}"));
    }
    if !excerpt.is_empty() {
        notice.push_str(&format!("\n\nWorker final output:\n{excerpt}"));
    }
    notice.push_str("\n\nReview the Worker's evidence (`review_project_work` / `get_project_assignment`), dispatch any ready follow-up work, or report verified delivery to the owner (`report_to_user`).");

    let wake_cmd = format!(
        "worker-wake:{assignment_id}:{mapped_status}:{}",
        now_unix_ms()
    );
    let _ = enqueue_live_turn(
        client,
        owner,
        parent_conv_id,
        &notice,
        wake_cfg,
        None,
        false,
        false,
        &wake_cmd,
    );
}

pub(super) fn tool_get_project_workers(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let scope = args
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("project");
    let include_completed = args
        .get("include_completed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100) as usize;
    let target_project = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(str::trim);
    let filter_project = match target_project {
        Some("all") => None,
        Some(p) if !p.is_empty() => Some(normalize_project_path(p)),
        _ if scope == "all"
            || cc.role == SessionRole::GlobalRouterL0 && target_project.is_none() =>
        {
            None
        }
        _ => Some(effective_project_path(cc, args)),
    };

    let rows = match record_list(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        None,
        200,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error listing project workers: {err}"),
                is_error: true,
            }
        }
    };

    let mut workers: Vec<Value> = rows
        .into_iter()
        .filter_map(|row| row.get("value").cloned())
        .filter(|doc| {
            if let Some(ref proj) = filter_project {
                let p = doc["project_path"].as_str().unwrap_or("");
                if normalize_project_path(p) != *proj
                    && doc["parent_conversation_id"].as_str() != Some(cc.storage.conversation_id)
                {
                    return false;
                }
            }
            let st = doc["status"].as_str().unwrap_or("");
            if scope == "active" || !include_completed {
                matches!(st, "running" | "pending" | "queued")
            } else {
                true
            }
        })
        .collect();
    workers.sort_by(|a, b| {
        let ta = a["created_at_ms"].as_u64().unwrap_or(0);
        let tb = b["created_at_ms"].as_u64().unwrap_or(0);
        tb.cmp(&ta)
    });
    workers.truncate(limit);

    ToolRun::Finished {
        output: json!({
            "count": workers.len(),
            "project_filter": filter_project,
            "workers": workers,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn find_assignment(
    client: &StorageV2Client,
    owner: u64,
    id_or_conv: &str,
) -> Result<Option<(String, Value, Option<u64>)>, String> {
    let direct = record_get(client, owner, WORKER_ASSIGNMENT_NAMESPACE, id_or_conv)?;
    if direct.get("value").is_some_and(Value::is_object) {
        return Ok(Some((
            id_or_conv.to_owned(),
            direct["value"].clone(),
            direct.get("version").and_then(Value::as_u64),
        )));
    }
    let rows = record_list(client, owner, WORKER_ASSIGNMENT_NAMESPACE, None, 200)?;
    for row in rows {
        let key = row["key"].as_str().unwrap_or("").to_owned();
        let val = &row["value"];
        if val["worker_conversation_id"].as_str() == Some(id_or_conv)
            || val["assignment_id"].as_str() == Some(id_or_conv)
        {
            return Ok(Some((
                key,
                val.clone(),
                row.get("version").and_then(Value::as_u64),
            )));
        }
    }
    Ok(None)
}

pub(super) fn tool_get_project_assignment(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output:
                "Error: get_project_assignment requires `assignment_id` or `worker_conversation_id`"
                    .into(),
            is_error: true,
        };
    };
    let include_diff = args
        .get("include_diff")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let found = match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
        Ok(Some((_, doc, _))) => doc,
        Ok(None) => {
            return ToolRun::Finished {
                output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                is_error: true,
            }
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading assignment: {err}"),
                is_error: true,
            }
        }
    };

    let mut result = found.clone();
    if include_diff {
        if let Some(ws) = found["workspace"]
            .as_str()
            .filter(|s| Path::new(s).is_dir())
        {
            let ws_path = Path::new(ws);
            if is_git_repo(ws_path) {
                let status = git_output(ws_path, &["status", "--short"]).ok();
                let log = match found["base_commit"].as_str() {
                    Some(base) => {
                        git_output(ws_path, &["log", "--oneline", &format!("{base}..HEAD")]).ok()
                    }
                    None => git_output(ws_path, &["log", "--oneline", "-n", "10"]).ok(),
                };
                let diff_stat = match found["base_commit"].as_str() {
                    Some(base) => git_output(ws_path, &["diff", "--stat", base, "HEAD"]).ok(),
                    None => git_output(ws_path, &["diff", "--stat"]).ok(),
                };
                result["git"] = json!({
                    "status": status,
                    "commits": log,
                    "diff_stat": diff_stat,
                });
            }
        }
    }
    ToolRun::Finished {
        output: result.to_string(),
        is_error: false,
    }
}

pub(super) fn tool_dispatch_project_assignment(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: dispatch_project_assignment requires `assignment_id`".into(),
            is_error: true,
        };
    };
    let Some(instruction) = args
        .get("instruction")
        .or_else(|| args.get("brief"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: dispatch_project_assignment requires `instruction`".into(),
            is_error: true,
        };
    };
    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                    is_error: true,
                }
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                }
            }
        };
    let worker_conv = doc["worker_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let workspace = doc["workspace"].as_str().unwrap_or("").to_owned();
    let project_path = doc["project_path"].as_str().unwrap_or("").to_owned();
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| doc["model"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "default".to_owned());

    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    cfg.insert("projectPath".into(), json!(workspace));
    cfg.insert("workspace".into(), json!(workspace));
    cfg.insert("canonicalProjectPath".into(), json!(project_path));
    cfg.insert(
        DELEGATED_WORKER_SCOPE_KEY.into(),
        json!({
            "owner": cc.storage.owner_user_id,
            "assignmentId": key,
            "parentConversationId": doc["parent_conversation_id"],
            "projectPath": project_path,
            "workspace": workspace,
            "branch": doc["branch"],
            "baseCommit": doc["base_commit"],
            "title": doc["title"],
        }),
    );

    let cmd_id = cc.storage.cmd_id(&format!("dispatch-asgn:{key}"));
    match enqueue_live_turn(
        cc.storage.client,
        cc.storage.owner_user_id,
        &worker_conv,
        instruction,
        cfg,
        None,
        false,
        false,
        &cmd_id,
    ) {
        Ok(res) => {
            doc["status"] = json!("running");
            doc["updated_at"] = json!(now_iso());
            let _ = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!("dispatch-asgn-rec:{key}")),
            );
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "assignment_id": key,
                    "worker_conversation_id": worker_conv,
                    "status": "running",
                    "attempt_id": res["attempt"]["attemptId"],
                })
                .to_string(),
                is_error: false,
            }
        }
        Err(err) => ToolRun::Finished {
            output: format!("Error dispatching follow-up to worker {worker_conv}: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn cancel_conversation_execution(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    registry: Option<&ActiveTurnRegistry>,
    reason: &str,
    cmd_tag: &str,
) -> Value {
    let mut cancelled_local = 0usize;
    let mut cancelled_jobs = Vec::new();
    let active_payload = json!({ "user_id": owner, "conversation_id": conv_id });
    if let Ok(Value::Array(jobs)) = client.query(
        "worker_job.active.list",
        active_payload.as_object(),
        None,
        None,
    ) {
        for job in jobs {
            if let Some(task_id) = job["taskId"].as_str().or_else(|| job["task_id"].as_str()) {
                if let Some(reg) = registry {
                    if reg.abort_owned(owner, task_id, reason).is_some() {
                        cancelled_local += 1;
                    }
                }
                let cancel_p = json!({
                    "user_id": owner,
                    "task_id": task_id,
                    "reason": reason,
                });
                if client
                    .command(
                        "worker_job.request_cancel",
                        cancel_p.as_object(),
                        Some(&format!("{cmd_tag}:{task_id}")),
                        None,
                    )
                    .is_ok()
                {
                    cancelled_jobs.push(task_id.to_owned());
                }
            }
        }
    }
    json!({
        "conversation_id": conv_id,
        "cancelled_local": cancelled_local,
        "cancelled_jobs": cancelled_jobs,
    })
}

pub(super) fn tool_cancel_project_work(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output:
                "Error: cancel_project_work requires `assignment_id` or `worker_conversation_id`"
                    .into(),
            is_error: true,
        };
    };
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("coordinator_cancel");
    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                let res = cancel_conversation_execution(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    lookup.trim(),
                    cc.registry,
                    reason,
                    &cc.storage.cmd_id("cancel-work"),
                );
                return ToolRun::Finished {
                    output: json!({"ok": true, "cancel": res}).to_string(),
                    is_error: false,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                }
            }
        };
    let worker_conv = doc["worker_conversation_id"]
        .as_str()
        .unwrap_or(lookup.trim())
        .to_owned();
    let cancel_res = cancel_conversation_execution(
        cc.storage.client,
        cc.storage.owner_user_id,
        &worker_conv,
        cc.registry,
        reason,
        &cc.storage.cmd_id(&format!("cancel-work:{key}")),
    );
    doc["status"] = json!("cancelled");
    doc["cancel_reason"] = json!(reason);
    doc["updated_at"] = json!(now_iso());
    let _ = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        &key,
        doc,
        version,
        &cc.storage.cmd_id(&format!("cancel-work-rec:{key}")),
    );
    ToolRun::Finished {
        output: json!({
            "ok": true,
            "assignment_id": key,
            "worker_conversation_id": worker_conv,
            "status": "cancelled",
            "cancel": cancel_res,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_review_project_work(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: review_project_work requires `assignment_id`".into(),
            is_error: true,
        };
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("inspect");
    let feedback = args.get("feedback").and_then(Value::as_str).unwrap_or("");
    let land = args.get("land").and_then(Value::as_bool).unwrap_or(false);

    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                    is_error: true,
                }
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                }
            }
        };

    match action {
        "inspect" => {
            tool_get_project_assignment(cc, &json!({"assignment_id": key, "include_diff": true}))
        }
        "rework" => {
            if feedback.trim().is_empty() {
                return ToolRun::Finished {
                    output: "Error: review_project_work(action=\"rework\") requires `feedback`"
                        .into(),
                    is_error: true,
                };
            }
            tool_dispatch_project_assignment(
                cc,
                &json!({
                    "assignment_id": key,
                    "instruction": format!("[Coordinator Review — Rework Requested]\n{feedback}"),
                }),
            )
        }
        "reject" => {
            doc["review_status"] = json!("rejected");
            doc["review_feedback"] = json!(feedback);
            doc["updated_at"] = json!(now_iso());
            let _ = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!("review-reject:{key}")),
            );
            ToolRun::Finished {
                output: json!({"ok": true, "assignment_id": key, "review_status": "rejected"})
                    .to_string(),
                is_error: false,
            }
        }
        "accept" => {
            let mut landed_sha = None;
            let mut land_note = None;
            if land {
                if let (Some(project), Some(branch)) =
                    (doc["project_path"].as_str(), doc["branch"].as_str())
                {
                    let proj_path = Path::new(project);
                    if is_git_repo(proj_path) {
                        match git_output(
                            proj_path,
                            &[
                                "merge",
                                "--no-ff",
                                branch,
                                "-m",
                                &format!("Merge worker assignment {key} ({branch})"),
                            ],
                        ) {
                            Ok(_) => {
                                landed_sha = git_output(proj_path, &["rev-parse", "HEAD"]).ok();
                                land_note = Some(format!("Merged {branch} into {project}"));
                            }
                            Err(err) => {
                                let _ = git_output(proj_path, &["merge", "--abort"]);
                                return ToolRun::Finished {
                                    output: json!({
                                        "ok": false,
                                        "error": "merge_failed",
                                        "detail": err,
                                        "branch": branch,
                                    })
                                    .to_string(),
                                    is_error: true,
                                };
                            }
                        }
                    }
                }
            }
            doc["review_status"] = json!("accepted");
            doc["review_feedback"] = json!(feedback);
            doc["landed_sha"] = json!(landed_sha);
            doc["updated_at"] = json!(now_iso());
            let _ = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!("review-accept:{key}")),
            );
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "assignment_id": key,
                    "review_status": "accepted",
                    "landed_sha": landed_sha,
                    "land_note": land_note,
                })
                .to_string(),
                is_error: false,
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: unsupported review action {other:?}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_finish_project_request(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let outcome = args
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("complete");
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let project_path = effective_project_path(cc, args);
    let key = format!("req:{}:{}", cc.storage.conversation_id, now_unix_ms());
    let rec = json!({
        "conversation_id": cc.storage.conversation_id,
        "project_path": project_path,
        "outcome": outcome,
        "summary": summary,
        "assignment_ids": args.get("assignment_ids").cloned().unwrap_or_else(|| json!([])),
        "finished_at": now_iso(),
    });
    match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        "project.request.outcomes.v1",
        &key,
        rec.clone(),
        None,
        &cc.storage.cmd_id("finish-req"),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "record": rec}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error recording finished project request: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_request_user_decision(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(question) = args
        .get("question")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: request_user_decision requires `question`".into(),
            is_error: true,
        };
    };
    let decision_id = short_id(
        "hg",
        &format!(
            "{}:{}:{}",
            cc.storage.conversation_id,
            cc.storage.call_id,
            now_unix_ms()
        ),
    );
    let project_path = effective_project_path(cc, args);
    let rec = json!({
        "id": decision_id,
        "user_id": cc.storage.owner_user_id,
        "conversation_id": cc.storage.conversation_id,
        "project_path": project_path,
        "question": question,
        "recommendation": args.get("recommendation").cloned().unwrap_or(Value::Null),
        "options": args.get("options").cloned().unwrap_or_else(|| json!([])),
        "blocking": args.get("blocking").and_then(Value::as_bool).unwrap_or(false),
        "status": "pending",
        "created_at": now_iso(),
    });
    match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        QUESTIONS_NAMESPACE,
        &decision_id,
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("user-decision:{decision_id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "question_id": decision_id, "decision": rec}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error storing user decision request: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_list_project_leads(cc: &CoordinationContext<'_>) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let rows = match record_list(
        cc.storage.client,
        cc.storage.owner_user_id,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{}:", cc.storage.owner_user_id)),
        200,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error listing project leads: {err}"),
                is_error: true,
            }
        }
    };
    let router_home = cc
        .data_root
        .map(|r| router_home_path(r, cc.storage.owner_user_id));
    let watchdog_home = cc
        .data_root
        .map(|r| watchdog_home_path(r, cc.storage.owner_user_id));
    let mut leads = Vec::new();
    for row in rows {
        let val = &row["value"];
        let proj = val["projectPath"].as_str().unwrap_or("");
        let conv_id = val["conversationId"].as_str().unwrap_or("");
        if proj.is_empty() || conv_id.is_empty() {
            continue;
        }
        let kind = if router_home.as_deref() == Some(proj) {
            "global_router"
        } else if watchdog_home.as_deref() == Some(proj) {
            "watchdog"
        } else {
            "project_coordinator"
        };
        leads.push(json!({
            "project_path": proj,
            "conversation_id": conv_id,
            "kind": kind,
            "status": val.get("lifecycleState").and_then(Value::as_str).unwrap_or("active"),
            "version": row.get("version"),
        }));
    }
    ToolRun::Finished {
        output: json!({"count": leads.len(), "leads": leads}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_repair_project(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let project_path = effective_project_path(cc, args);
    let prune = args
        .get("prune_worktrees")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut actions = Vec::new();
    let dir = Path::new(&project_path);
    if prune && dir.is_dir() && is_git_repo(dir) {
        match git_output(dir, &["worktree", "prune"]) {
            Ok(_) => actions.push("git worktree prune: ok".to_owned()),
            Err(err) => actions.push(format!("git worktree prune failed: {err}")),
        }
    }
    let key = binding_key(cc.storage.owner_user_id, &project_path);
    let binding = record_get(
        cc.storage.client,
        cc.storage.owner_user_id,
        COORDINATION_BINDING_NAMESPACE,
        &key,
    )
    .ok();
    ToolRun::Finished {
        output: json!({
            "ok": true,
            "project_path": project_path,
            "directory_exists": dir.is_dir(),
            "is_git_repo": dir.is_dir() && is_git_repo(dir),
            "binding_present": binding.as_ref().is_some_and(|v| v.get("value").is_some_and(Value::is_object)),
            "actions": actions,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_restart_server(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role != SessionRole::GlobalRouterL0 {
        return ToolRun::RefusedBeforeEntry {
            reason: "restart_server requires GlobalRouterL0".into(),
        };
    }
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("global_router_restart");
    let port = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok());
    let Some(port) = port else {
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "supervisor_unavailable",
                "detail": "TOFU_SUPERVISOR_PORT is not configured in this process.",
            })
            .to_string(),
            is_error: true,
        };
    };
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    let body = json!({
        "source": "global_router_tool",
        "reason": reason,
        "conversationId": cc.storage.conversation_id,
    })
    .to_string();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = std::time::Duration::from_secs(10);
    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(s) => s,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error contacting supervisor at 127.0.0.1:{port}: {err}"),
                is_error: true,
            };
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "POST /restart HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    if let Err(err) = stream.write_all(req.as_bytes()) {
        return ToolRun::Finished {
            output: format!("Error writing supervisor restart request: {err}"),
            is_error: true,
        };
    }
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    let status_line = raw.lines().next().unwrap_or("");
    let ok = status_line.contains(" 200 ") || status_line.contains(" 202 ");
    ToolRun::Finished {
        output: json!({
            "ok": ok,
            "status_line": status_line,
            "reason": reason,
        })
        .to_string(),
        is_error: !ok,
    }
}

// ── Conversation inspection & control ────────────────────────────────────────

/// One conversation catalog row as this tool reports it. Storage wraps each
/// header in `metadata`, so identity, title and timestamps live there rather
/// than at the row's top level; a row without an id cannot be named by the
/// caller and is dropped.
fn conversation_catalog_row(
    row: &Value,
    project_filter: Option<&str>,
    prefix: Option<&str>,
) -> Option<Value> {
    let meta = row.get("metadata").unwrap_or(row);
    let id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    if prefix.is_some_and(|prefix| !id.starts_with(prefix)) {
        return None;
    }
    let settings = meta.get("settings").or_else(|| row.get("settings"));
    let proj = settings
        .and_then(|settings| settings.get("projectPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if project_filter.is_some_and(|filter| normalize_project_path(proj) != filter) {
        return None;
    }
    Some(json!({
        "id": id,
        "title": meta.get("title").and_then(Value::as_str).unwrap_or(""),
        "project_path": proj,
        "updated_at": meta
            .get("updated_at")
            .and_then(Value::as_u64)
            .or_else(|| meta.get("updatedAt").and_then(Value::as_u64)),
        "rev": meta.get("rev").and_then(Value::as_u64),
    }))
}

/// The exclusive cursor after a catalog page's last row, or `None` when the
/// row cannot position the next page.
fn catalog_page_cursor(items: &[Value]) -> Option<(u64, String)> {
    let last = items.last()?;
    let meta = last.get("metadata").unwrap_or(last);
    let updated_at_ms = meta.get("updated_at").and_then(Value::as_u64)?;
    let id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    Some((updated_at_ms, id.to_owned()))
}

pub(super) fn tool_list_conversations(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(40)
        .clamp(1, 100) as usize;
    let project_filter = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let prefix = args.get("prefix").and_then(Value::as_str);

    // Page through the byte-bounded catalog instead of one unbounded list:
    // each request carries at most `limit` rows projected to the one settings
    // key this tool reads, and the cursor advances over scanned rows (matched
    // or not) until enough matches are found or the catalog is exhausted.
    // The previous single `limit * 3` full-settings list failed outright once
    // the owner's history outgrew the response byte budget.
    let mut items = Vec::new();
    let mut cursor: Option<(u64, String)> = None;
    loop {
        let mut payload = json!({
            "user_id": cc.storage.owner_user_id,
            "catalog_page": true,
            "include_messages": false,
            "order_by": "updated_at_desc",
            "limit": limit,
            "settings_keys": ["projectPath"],
        });
        if let Some((before_updated_at, before_id)) = &cursor {
            payload["before_updated_at"] = json!(before_updated_at);
            payload["before_id"] = json!(before_id);
        }
        let raw =
            match cc
                .storage
                .client
                .query("conversation.list", payload.as_object(), None, None)
            {
                Ok(v) => v,
                Err(err) => return storage_err_run("list_conversations", err),
            };
        let (rows, has_more) = match &raw {
            Value::Object(page) => (
                page.get("items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                page.get("has_more")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            Value::Array(rows) => (rows.clone(), false),
            _ => (Vec::new(), false),
        };
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            if let Some(item) = conversation_catalog_row(row, project_filter.as_deref(), prefix) {
                items.push(item);
                if items.len() >= limit {
                    break;
                }
            }
        }
        if items.len() >= limit || !has_more {
            break;
        }
        let Some(next_cursor) = catalog_page_cursor(&rows) else {
            break;
        };
        if cursor.as_ref() == Some(&next_cursor) {
            break;
        }
        cursor = Some(next_cursor);
    }
    ToolRun::Finished {
        output: json!({"count": items.len(), "conversations": items}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_get_conversation(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .or_else(|| args.get("conv_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: get_conversation requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let tail = args
        .get("tail")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;
    let doc = match read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        conv_id.trim(),
        true,
    ) {
        Ok(d) if !d.is_null() => d,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({"error": "conversation_not_found", "conversation_id": conv_id})
                    .to_string(),
                is_error: true,
            }
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading conversation {conv_id}: {err}"),
                is_error: true,
            }
        }
    };
    let messages = doc
        .get("messages")
        .and_then(Value::as_array)
        .map(|arr| {
            let start = arr.len().saturating_sub(tail);
            arr[start..]
                .iter()
                .map(|m| {
                    let content = m["content"].as_str().unwrap_or("");
                    let truncated: String = content.chars().take(2000).collect();
                    json!({
                        "role": m["role"],
                        "content": truncated,
                        "timestamp": m["timestamp"],
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    ToolRun::Finished {
        output: json!({
            "conversation_id": conv_id.trim(),
            "title": doc["title"].as_str().or_else(|| doc["metadata"]["title"].as_str()).unwrap_or(""),
            "rev": doc["rev"].as_u64().or_else(|| doc["metadata"]["rev"].as_u64()),
            "settings": doc.get("settings").or_else(|| doc["metadata"].get("settings")),
            "total_messages": doc.get("messages").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
            "messages": messages,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_get_conversation_status(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .or_else(|| args.get("conv_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: get_conversation_status requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let conv_id = conv_id.trim();
    let doc =
        match read_conversation_doc(cc.storage.client, cc.storage.owner_user_id, conv_id, false) {
            Ok(d) if !d.is_null() => d,
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({"error": "conversation_not_found", "conversation_id": conv_id})
                        .to_string(),
                    is_error: true,
                }
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error inspecting conversation {conv_id}: {err}"),
                    is_error: true,
                }
            }
        };
    let active_jobs = cc
        .storage
        .client
        .query(
            "worker_job.active.list",
            json!({"user_id": cc.storage.owner_user_id, "conversation_id": conv_id}).as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let active = !active_jobs.is_empty();
    ToolRun::Finished {
        output: json!({
            "conversation_id": conv_id,
            "title": doc["title"].as_str().or_else(|| doc["metadata"]["title"].as_str()).unwrap_or(""),
            "rev": doc["rev"].as_u64().or_else(|| doc["metadata"]["rev"].as_u64()),
            "running": active,
            "active_jobs": active_jobs,
            "settings": doc.get("settings").or_else(|| doc["metadata"].get("settings")),
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_create_conversation(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let conv_id = short_id(
        "conv",
        &format!(
            "{}:{}:{}",
            cc.storage.owner_user_id,
            cc.storage.call_id,
            now_unix_ms()
        ),
    );
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("New conversation");
    let project_path = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            resolve_conversation_model(
                cc.storage.client,
                cc.storage.owner_user_id,
                cc.storage.conversation_id,
                None,
                cc.data_root,
            )
        });
    let now_ms = now_unix_ms();
    let mut settings = Map::new();
    if let Some(ref p) = project_path {
        settings.insert("projectPath".into(), json!(p));
    }
    if let Some(ref m) = model {
        settings.insert("model".into(), json!(m));
    }

    if let Some(initial) = args
        .get("initial_message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut cfg = settings.clone();
        if let Some(ref p) = project_path {
            cfg.insert("workspace".into(), json!(p));
        }
        let defaults =
            json!({"title": title, "createdAt": now_ms, "settings": Value::Object(settings)});
        match enqueue_live_turn(
            cc.storage.client,
            cc.storage.owner_user_id,
            &conv_id,
            initial,
            cfg,
            Some(defaults),
            true,
            false,
            &cc.storage.cmd_id(&format!("create-conv:{conv_id}")),
        ) {
            Ok(res) => ToolRun::Finished {
                output: json!({"ok": true, "conversation_id": conv_id, "dispatched": true, "turn": res["turn"]}).to_string(),
                is_error: false,
            },
            Err(err) => ToolRun::Finished {
                output: format!("Error creating conversation: {err}"),
                is_error: true,
            },
        }
    } else {
        let create_p = json!({
            "conv_id": conv_id,
            "user_id": cc.storage.owner_user_id,
            "title": title,
            "created_at": now_ms,
            "updated_at": now_ms,
            "settings": Value::Object(settings),
        });
        match cc.storage.client.command(
            "conversation.create",
            create_p.as_object(),
            Some(&cc.storage.cmd_id(&format!("create-conv:{conv_id}"))),
            None,
        ) {
            Ok(_) => ToolRun::Finished {
                output: json!({"ok": true, "conversation_id": conv_id, "title": title}).to_string(),
                is_error: false,
            },
            Err(err) => storage_err_run("create_conversation", err),
        }
    }
}

pub(super) fn tool_control_conversation(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: control_conversation requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let conv_id = conv_id.trim();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    match action {
        "status" => tool_get_conversation_status(cc, args),
        "stop" | "abort" => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("control_conversation_stop");
            let res = cancel_conversation_execution(
                cc.storage.client,
                cc.storage.owner_user_id,
                conv_id,
                cc.registry,
                reason,
                &cc.storage.cmd_id(&format!("ctrl-stop:{conv_id}")),
            );
            ToolRun::Finished {
                output: json!({"ok": true, "action": "stop", "result": res}).to_string(),
                is_error: false,
            }
        }
        "steer" | "follow_up" => {
            let Some(instruction) = args
                .get("instruction")
                .or_else(|| args.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: format!(
                        "Error: control_conversation(action={action:?}) requires `instruction`"
                    ),
                    is_error: true,
                };
            };
            let model = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    resolve_conversation_model(
                        cc.storage.client,
                        cc.storage.owner_user_id,
                        conv_id,
                        Some(cc.storage.conversation_id),
                        cc.data_root,
                    )
                })
                .unwrap_or_else(|| "default".to_owned());
            let mut cfg = Map::new();
            cfg.insert("model".into(), json!(model));
            if let Ok(doc) =
                read_conversation_doc(cc.storage.client, cc.storage.owner_user_id, conv_id, false)
            {
                if let Some(proj) = doc
                    .get("settings")
                    .or_else(|| doc["metadata"].get("settings"))
                    .and_then(|s| s.get("projectPath"))
                    .and_then(Value::as_str)
                {
                    cfg.insert("projectPath".into(), json!(proj));
                    cfg.insert("workspace".into(), json!(proj));
                }
            }
            let cmd = args
                .get("idempotency_key")
                .and_then(Value::as_str)
                .map(|k| format!("ctrl-follow:{conv_id}:{k}"))
                .unwrap_or_else(|| cc.storage.cmd_id(&format!("ctrl-follow:{conv_id}")));
            match enqueue_live_turn(
                cc.storage.client,
                cc.storage.owner_user_id,
                conv_id,
                instruction,
                cfg,
                None,
                false,
                false,
                &cmd,
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": action,
                        "conversation_id": conv_id,
                        "attempt_id": res["attempt"]["attemptId"],
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error sending {action} to {conv_id}: {err}"),
                    is_error: true,
                },
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: unsupported control_conversation action {other:?}"),
            is_error: true,
        },
    }
}

// ── Project mailbox tools ────────────────────────────────────────────────────

pub(super) fn tool_send_project_message(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(body) = args
        .get("body")
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: send_project_message requires `body`".into(),
            is_error: true,
        };
    };
    let target_project = args
        .get("target_project_path")
        .or_else(|| args.get("project_path"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| effective_project_path(cc, args));
    let msg_id = short_id(
        "pmsg",
        &format!(
            "{}:{}:{}:{}",
            cc.storage.owner_user_id,
            target_project,
            args.get("idempotency_key")
                .and_then(Value::as_str)
                .unwrap_or(cc.storage.call_id),
            now_unix_ms()
        ),
    );
    let rec = json!({
        "message_id": msg_id,
        "from_conversation_id": cc.storage.conversation_id,
        "from_project_path": effective_project_path(cc, &json!({})),
        "target_project_path": target_project,
        "target_conversation_id": args.get("target_conversation_id").cloned().unwrap_or(Value::Null),
        "subject": args.get("subject").and_then(Value::as_str).unwrap_or(""),
        "body": body,
        "priority": args.get("priority").and_then(Value::as_str).unwrap_or("normal"),
        "status": "unread",
        "created_at": now_iso(),
        "created_at_ms": now_unix_ms(),
    });
    match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        PROJECT_MAILBOX_NAMESPACE,
        &msg_id,
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("proj-msg:{msg_id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "message_id": msg_id, "message": rec}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error sending project message: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_get_project_messages(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let target_project = effective_project_path(cc, args);
    let unread_only = args
        .get("unread_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 100) as usize;
    let rows = match record_list(
        cc.storage.client,
        cc.storage.owner_user_id,
        PROJECT_MAILBOX_NAMESPACE,
        None,
        200,
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading project messages: {err}"),
                is_error: true,
            }
        }
    };
    let mut msgs: Vec<Value> = rows
        .into_iter()
        .filter_map(|r| r.get("value").cloned())
        .filter(|m| {
            let matches_target = m["target_project_path"].as_str() == Some(target_project.as_str())
                || m["target_conversation_id"].as_str() == Some(cc.storage.conversation_id)
                || cc.role == SessionRole::GlobalRouterL0;
            if !matches_target {
                return false;
            }
            if unread_only {
                m["status"].as_str() == Some("unread")
            } else {
                true
            }
        })
        .collect();
    msgs.sort_by(|a, b| {
        b["created_at_ms"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["created_at_ms"].as_u64().unwrap_or(0))
    });
    msgs.truncate(limit);
    ToolRun::Finished {
        output: json!({"count": msgs.len(), "messages": msgs}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_consider_project_message(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(msg_id) = args
        .get("message_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: consider_project_message requires `message_id`".into(),
            is_error: true,
        };
    };
    let status = args
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("handled");
    let note = args.get("note").and_then(Value::as_str).unwrap_or("");
    let existing = match record_get(
        cc.storage.client,
        cc.storage.owner_user_id,
        PROJECT_MAILBOX_NAMESPACE,
        msg_id.trim(),
    ) {
        Ok(v) if v.get("value").is_some_and(Value::is_object) => v,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({"error": "message_not_found", "message_id": msg_id}).to_string(),
                is_error: true,
            }
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading message: {err}"),
                is_error: true,
            }
        }
    };
    let mut doc = existing["value"].clone();
    doc["status"] = json!(status);
    doc["handled_note"] = json!(note);
    doc["handled_at"] = json!(now_iso());
    match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        PROJECT_MAILBOX_NAMESPACE,
        msg_id.trim(),
        doc.clone(),
        existing.get("version").and_then(Value::as_u64),
        &cc.storage.cmd_id(&format!("consider-msg:{msg_id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "message": doc}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error updating message: {err}"),
            is_error: true,
        },
    }
}

/// Inspect delegated Worker assignment status for Coordinator `poll` calls.
pub(super) fn poll_delegated_workers(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    ids: &[String],
) -> Value {
    let mut items = Vec::new();
    if ids.is_empty() {
        if let Ok(rows) = record_list(client, owner, WORKER_ASSIGNMENT_NAMESPACE, None, 100) {
            for row in rows {
                let v = &row["value"];
                if v["parent_conversation_id"].as_str() == Some(parent_conv_id) {
                    items.push(v.clone());
                }
            }
        }
    } else {
        for id in ids {
            if let Ok(Some((_, doc, _))) = find_assignment(client, owner, id) {
                items.push(doc);
            }
        }
    }
    json!({"count": items.len(), "workers": items})
}

#[cfg(test)]
mod list_conversations_tests {
    use super::*;

    fn catalog_row(id: &str, updated_at: u64, project: &str) -> Value {
        json!({
            "metadata": {
                "id": id,
                "title": format!("Title {id}"),
                "updated_at": updated_at,
                "rev": 7,
                "settings": {"projectPath": project},
            },
            "messages": [],
            "source": "sidecar",
        })
    }

    #[test]
    fn catalog_row_reads_identity_from_metadata() {
        let row = catalog_row("conv-1", 1234, "/tmp/project-a");
        let item = conversation_catalog_row(&row, None, None).unwrap();
        assert_eq!(item["id"], "conv-1");
        assert_eq!(item["title"], "Title conv-1");
        assert_eq!(item["project_path"], "/tmp/project-a");
        assert_eq!(item["updated_at"], 1234);
        assert_eq!(item["rev"], 7);
    }

    #[test]
    fn catalog_row_drops_unusable_or_filtered_rows() {
        let row = catalog_row("conv-1", 1234, "/tmp/project-a");
        assert!(conversation_catalog_row(&row, Some("/tmp/other"), None).is_none());
        assert!(conversation_catalog_row(&row, None, Some("worker-")).is_none());
        let anonymous = json!({"metadata": {"title": "no id"}});
        assert!(conversation_catalog_row(&anonymous, None, None).is_none());
        assert!(conversation_catalog_row(&Value::Null, None, None).is_none());
    }

    #[test]
    fn page_cursor_uses_the_last_scanned_row() {
        let rows = vec![
            catalog_row("conv-2", 2000, "/tmp/project-a"),
            catalog_row("conv-1", 1000, "/tmp/project-b"),
        ];
        assert_eq!(
            catalog_page_cursor(&rows),
            Some((1000, "conv-1".to_owned()))
        );
        assert_eq!(catalog_page_cursor(&[]), None);
        let unpositioned = vec![json!({"metadata": {"id": "conv-9"}})];
        assert_eq!(catalog_page_cursor(&unpositioned), None);
    }
}
