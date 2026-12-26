//! Storage-optional worktree sub-agent runner, deterministic pre-settlement /
//! pre-land verification gates, and conflict-self-healing landing cycle.
//!
//! Shared by both `tofu-engine serve` (`serve::swarm_native`) and standalone
//! `AgentRunner` callers without requiring `ServeContext` or `StorageV2Client`.
//! Runs every sub-agent on the single shared [`super::session::run_with_runtime`]
//! engine loop (Principle 4: commonality before machinery).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
#[cfg(test)]
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_paper::build_runner::toolchain::subprocess_output_max_bytes;
use tofu_project::green_spine::{
    load_green_spine_config, verify_and_bisect_green_spine, GreenSpineConfig, GreenSpineReport,
    IntegrationRadar,
};
use tofu_storage_client::StorageV2Client;

use super::cancel::CancelToken;
use super::ledger_runtime::{LedgerStorageConfig, StorageLedgerPort};
use super::ports::{
    CommandVerificationHook, DurableStore, HarnessHook, HookDecision, NullEventSink, ProviderPort,
    ProviderRequest, SettleDecision, StoreError, StreamItem, ToolPort,
};
use super::redaction::SettlementRedactor;
use super::resident::ActiveTurnRegistry;
use super::session::{run_with_runtime, LedgerBinding, Ports, RuntimeOptions, SessionConfig};
use super::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT;
use super::tools::paper_studio::run_bounded_subprocess;
use super::tools::tool_role_policy::SessionRole;
use super::tools::ProductionToolPort;
use super::types::{EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun};

/// Read-only + shared artifact/memory tools exposed on the wire to
/// research/review/analyst/general/writer sub-agents.
pub const SUBAGENT_WIRE_READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "list_files",
    "glob",
    "grep_search",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_memories",
    "project_memory",
];

/// Canonical + alias read-only tools permitted by the read-only sub-agent `HarnessHook`.
pub const SUBAGENT_ALLOWED_READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "read_files",
    "list_files",
    "list_dir",
    "glob",
    "find_files",
    "grep_search",
    "search_files",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_memories",
    "knowledge_search",
    "search_knowledge",
    "knowledge_get",
    "knowledge_list",
    "project_memory",
];

/// Coding + verification tools exposed on the wire to writable `coder`/`worker`/`verifier` sub-agents.
pub const SUBAGENT_WIRE_WRITABLE_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "delete_file",
    "move_file",
    "apply_patch",
    "list_files",
    "glob",
    "grep_search",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
    "run_command",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_memories",
    "project_memory",
];

/// Canonical + alias tools permitted for writable `coder`/`worker`/`verifier` sub-agents.
pub const SUBAGENT_ALLOWED_WRITABLE_TOOLS: &[&str] = &[
    "read_file",
    "read_files",
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
    "list_files",
    "list_dir",
    "glob",
    "find_files",
    "grep_search",
    "search_files",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
    "run_command",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_memories",
    "knowledge_search",
    "search_knowledge",
    "knowledge_get",
    "knowledge_list",
    "project_memory",
];

#[cfg(test)]
fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn role_is_writable_by_default(role: &str) -> bool {
    matches!(role, "coder" | "worker" | "verifier")
}

pub fn role_has_readonly_tools(role: &str) -> bool {
    matches!(role, "researcher" | "analyst" | "reviewer" | "general")
}

pub fn subagent_tool_specs(writable: bool) -> Vec<Value> {
    let catalog = super::tools::surface::all_tool_specifications_ref();
    let names = if writable {
        SUBAGENT_WIRE_WRITABLE_TOOLS
    } else {
        SUBAGENT_WIRE_READ_ONLY_TOOLS
    };
    names
        .iter()
        .filter_map(|name| catalog.get(*name).cloned())
        .collect()
}

pub fn subagent_system_prompt(role: &str, writable: bool, use_tools: bool) -> String {
    if writable {
        match role {
            "verifier" => format!(
                "You are a focused `{role}` Swarm sub-agent inside an isolated workspace/worktree. \
                 Run concrete deterministic checks/tests (`run_command`), inspect diffs and code carefully, \
                 and return a concise, verified report with exact commands run and pass/fail evidence. \
                 Never ask the human directly."
            ),
            _ => format!(
                "You are a focused `{role}` Swarm sub-agent inside an isolated Git worktree. \
                 Read files before editing, implement the requested change cleanly, run verification tests \
                 via `run_command` to prove correctness, and summarize exact files changed and test results. \
                 Any clean changes in your worktree are automatically checkpoint-committed when you finish. \
                 Never ask the human directly."
            ),
        }
    } else if use_tools {
        format!(
            "You are a focused read-only `{role}` Swarm sub-agent. Inspect the workspace using your \
             read-only tools and shared artifacts as needed and return a concise, verified answer. \
             Never ask the human directly."
        )
    } else {
        format!(
            "You are a focused `{role}` sub-agent. Complete the assigned objective cleanly and concisely."
        )
    }
}

/// Composable [`HarnessHook`] enforcing strict tool allowlists for read-only or
/// writable sub-agents without requiring `SwarmSessionRegistry`.
pub struct SubagentToolAllowlistHook {
    pub writable: bool,
}

impl HarnessHook for SubagentToolAllowlistHook {
    fn before_tool(&self, _round: u32, call: &ToolCall, _cancel: &CancelToken) -> HookDecision {
        let allowed = if self.writable {
            SUBAGENT_ALLOWED_WRITABLE_TOOLS
        } else {
            SUBAGENT_ALLOWED_READ_ONLY_TOOLS
        };
        if allowed.contains(&call.name.as_str()) {
            HookDecision::Continue
        } else {
            HookDecision::Refuse {
                reason: if self.writable {
                    format!(
                        "Swarm coding sub-agent may not invoke restricted tool '{}'",
                        call.name
                    )
                } else {
                    format!(
                        "Sub-agent role is read-only and may not invoke tool '{}'",
                        call.name
                    )
                },
            }
        }
    }
}

/// Storage-free [`DurableStore`] for ephemeral sub-agent runs (enforces read-only
/// effect admission when `allow_mutating_tools == false`).
pub struct EphemeralSubagentStore {
    pub allow_read_only_tools: bool,
    pub allow_mutating_tools: bool,
}

impl EphemeralSubagentStore {
    fn admits_effect(&self, event: &Value) -> bool {
        if self.allow_mutating_tools {
            return true;
        }
        if !self.allow_read_only_tools {
            return false;
        }
        if event
            .pointer("/executionEffect/recovery")
            .and_then(Value::as_str)
            .is_none_or(|r| r == "read_only")
        {
            return true;
        }
        // Read-only sub-agents may write shared Swarm scratchpad artifacts.
        event.get("toolName").and_then(Value::as_str) == Some("store_artifact")
    }
}

fn store_refused(message: &str) -> StoreError {
    StoreError {
        code: "swarm_worker_settlement_refused".into(),
        message: message.into(),
        transient: false,
        not_dispatched: false,
    }
}

impl DurableStore for EphemeralSubagentStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        if self.admits_effect(intent) {
            Ok(())
        } else {
            Err(store_refused(
                "Sub-agent store only permits read-only tool calls",
            ))
        }
    }
    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        if self.admits_effect(settlement) {
            Ok(())
        } else {
            Err(store_refused(
                "Sub-agent store only permits read-only tool calls",
            ))
        }
    }
    fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
        Ok(())
    }
    fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
        Ok(())
    }
    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        Ok(Vec::new())
    }
    fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
}

struct TextOnlySubagentToolPort;

impl ToolPort for TextOnlySubagentToolPort {
    fn planner_text_only(&self) -> bool {
        true
    }

    fn has_working_facts(&self) -> bool {
        false
    }

    fn effect_class(&self, _name: &str) -> EffectClass {
        EffectClass::Mutating
    }

    fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
        ToolRun::RefusedBeforeEntry {
            reason: format!("Text-only sub-agent may not invoke tool '{}'", call.name),
        }
    }
}

// ── Git Worktree Isolation, Checkpointing, Cleanup & Safe Landing ────────────

pub fn canonical_path_string(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn build_git_command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args);
    cmd
}

fn run_git_command_bounded(
    cmd: &mut Command,
    label: &str,
    context: &str,
    timeout: Duration,
    max_stream_bytes: usize,
    reject_stdout_truncated: bool,
) -> Result<String, String> {
    let output = run_bounded_subprocess(cmd, timeout, max_stream_bytes, context).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            format!("{label} timed out: {e}")
        } else {
            format!("failed spawning {label}: {e}")
        }
    })?;
    if output.status.success() {
        if reject_stdout_truncated && output.stdout_truncated {
            return Err(format!(
                "{label} stdout exceeded the output limit ({max_stream_bytes} bytes)"
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Err(if !stderr.is_empty() { stderr } else { stdout })
    }
}

fn run_git_status_bounded(dir: &Path, args: &[&str], context: &str) -> std::io::Result<ExitStatus> {
    let mut cmd = build_git_command(dir, args);
    run_bounded_subprocess(
        &mut cmd,
        DEFAULT_DOMAIN_CLI_TIMEOUT,
        subprocess_output_max_bytes(),
        context,
    )
    .map(|out| out.status)
}

fn is_git_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> bool {
    run_git_status_bounded(
        dir,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        "subagent_runner_git_merge_base",
    )
    .is_ok_and(|s| s.success())
}

pub fn git_cmd_output(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = build_git_command(dir, args);
    let label = format!("git {}", args.join(" "));
    run_git_command_bounded(
        &mut cmd,
        &label,
        "subagent_runner_git",
        DEFAULT_DOMAIN_CLI_TIMEOUT,
        subprocess_output_max_bytes(),
        true,
    )
}

pub fn is_git_worktree(dir: &Path) -> bool {
    git_cmd_output(dir, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|out| out.trim() == "true")
}

pub fn sanitize_branch_segment(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    while out.starts_with('-') || out.starts_with('.') {
        out.remove(0);
    }
    while out.ends_with('-') || out.ends_with('.') {
        out.pop();
    }
    if out.is_empty() {
        "agent".to_owned()
    } else {
        out
    }
}

#[derive(Debug, Clone)]
pub struct PreparedSubagentWorkspace {
    pub project_path: String,
    pub workspace: PathBuf,
    pub branch: Option<String>,
    pub base_commit: Option<String>,
    pub managed_worktree: bool,
}

pub fn prepare_subagent_workspace(
    project_dir: &Path,
    worktree_root: &Path,
    run_id: &str,
    agent_id: &str,
    wants_worktree: bool,
    base_ref: Option<&str>,
) -> Result<PreparedSubagentWorkspace, String> {
    if !project_dir.is_dir() {
        return Err(format!(
            "Target project directory does not exist: {}",
            project_dir.display()
        ));
    }
    let project_path = canonical_path_string(project_dir);
    let canon_project = PathBuf::from(&project_path);
    let in_git = is_git_worktree(&canon_project);
    if !wants_worktree || !in_git {
        let base_commit = if in_git {
            git_cmd_output(&canon_project, &["rev-parse", "HEAD"]).ok()
        } else {
            None
        };
        return Ok(PreparedSubagentWorkspace {
            project_path,
            workspace: canon_project,
            branch: None,
            base_commit,
            managed_worktree: false,
        });
    }

    let run_short: String = run_id
        .trim_start_matches("run-")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    let run_tag = if run_short.is_empty() {
        "r0"
    } else {
        run_short.as_str()
    };
    let branch = format!("swarm/{run_tag}/{}", sanitize_branch_segment(agent_id));
    let env: HashMap<String, String> = std::env::vars().collect();
    let created = tofu_project::git_lanes_engine::create_worker_lane(
        &project_path,
        &branch,
        base_ref,
        worktree_root.to_str().ok_or("invalid worktree root")?,
        &env,
    )
    .map_err(|e| format!("failed creating isolated subagent worktree on `{project_path}`: {e}"))?;
    let wt_path = created["path"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| "missing worktree path from create_worker_lane".to_owned())?;
    let base_commit = created["head"].as_str().map(str::to_owned);
    Ok(PreparedSubagentWorkspace {
        project_path,
        workspace: wt_path,
        branch: Some(branch),
        base_commit,
        managed_worktree: true,
    })
}

pub fn worktree_dirty_files(workspace: &Path) -> Vec<String> {
    try_worktree_dirty_files(workspace).unwrap_or_default()
}

fn try_worktree_dirty_files(workspace: &Path) -> Result<Vec<String>, String> {
    git_cmd_output(workspace, &["status", "--porcelain"]).map(|out| {
        out.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

/// Auto-checkpoint uncommitted changes inside a managed worktree into a clean
/// Git commit so edits are never stranded outside `HEAD` when landing.
pub fn auto_checkpoint_worktree(workspace: &Path, agent_id: &str) -> Result<bool, String> {
    if try_worktree_dirty_files(workspace)?.is_empty() {
        return Ok(false);
    }
    commit_worktree_changes(workspace, agent_id)
}

/// A clean porcelain-v2 response already contains HEAD. Once an add or commit
/// has run, obtain fresh facts and keep the existing porcelain-v1 file format.
pub(in crate::engine) fn settled_worktree_status(
    workspace: &Path,
    checkpoint_agent: Option<&str>,
) -> Result<(String, Vec<String>), String> {
    if let Some(agent) = checkpoint_agent {
        let status = git_cmd_output(
            workspace,
            &["status", "--porcelain=v2", "--branch", "--no-ahead-behind"],
        )?;
        if status.lines().all(|line| line.starts_with("# ")) {
            let oid = status
                .lines()
                .find_map(|line| line.strip_prefix("# branch.oid "))
                .filter(|oid| !oid.is_empty() && oid.bytes().all(|c| c.is_ascii_hexdigit()))
                .ok_or_else(|| "Missing HEAD in Git worktree status".to_owned())?;
            return Ok((oid.to_owned(), Vec::new()));
        }
        commit_worktree_changes(workspace, agent)?;
    }
    let head = git_cmd_output(workspace, &["rev-parse", "HEAD"])?;
    Ok((head, try_worktree_dirty_files(workspace)?))
}

fn commit_worktree_changes(workspace: &Path, agent_id: &str) -> Result<bool, String> {
    git_cmd_output(workspace, &["add", "-A"])?;
    let staged = run_git_status_bounded(
        workspace,
        &["diff", "--cached", "--quiet"],
        "subagent_runner_git_diff_cached",
    )
    .map_err(|e| format!("git diff --cached failed: {e}"))?;
    if staged.success() {
        return Ok(false);
    }
    if staged.code() != Some(1) {
        return Err(format!(
            "Could not check staged worktree changes ({staged})"
        ));
    }
    let msg = format!("swarm({agent_id}): checkpoint");
    git_cmd_output(
        workspace,
        &[
            "-c",
            "user.name=ToFu Swarm",
            "-c",
            "user.email=swarm@tofu.local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            &msg,
        ],
    )?;
    Ok(true)
}

#[derive(Debug, Clone)]
pub struct SubagentLandOutcome {
    pub landed: bool,
    pub landed_sha: Option<String>,
    pub cleaned_worktree: bool,
    pub conflict: bool,
    pub conflict_paths: Vec<String>,
    pub reason: Option<String>,
}

/// Safely land an isolated sub-agent branch into its canonical target project
/// checkout via `tofu_project::git_landing_engine::publication::land`
/// (preserving unrelated dirty edits in the target checkout), verify ancestry,
/// and reclaim the clean worktree + merged branch.
pub fn land_subagent_branch(
    project_path: &Path,
    worktree_root: &Path,
    branch: &str,
    expected_tip: Option<&str>,
    workspace: Option<&Path>,
) -> Result<SubagentLandOutcome, String> {
    if !project_path.is_dir() || !is_git_worktree(project_path) {
        return Err(format!(
            "Target project is not a git worktree: {}",
            project_path.display()
        ));
    }
    if let Some(ws) = workspace.filter(|p| p.is_dir()) {
        let dirty = try_worktree_dirty_files(ws)?;
        if !dirty.is_empty() {
            return Err(format!(
                "Refusing to land branch `{branch}` while worktree still has {} uncommitted file(s)",
                dirty.len()
            ));
        }
    }
    let tip = match expected_tip.filter(|s| !s.is_empty()) {
        Some(sha) => sha.to_owned(),
        None => git_cmd_output(project_path, &["rev-parse", "--verify", branch])
            .map_err(|e| format!("Branch `{branch}` does not exist in target repo: {e}"))?,
    };
    let head_before = git_cmd_output(project_path, &["rev-parse", "HEAD"])?;
    if tip == head_before {
        let cleaned =
            cleanup_subagent_worktree(project_path, worktree_root, branch, workspace, true, false)
                .unwrap_or(false);
        return Ok(SubagentLandOutcome {
            landed: false,
            landed_sha: None,
            cleaned_worktree: cleaned,
            conflict: false,
            conflict_paths: Vec::new(),
            reason: Some("Branch has no new commits beyond target HEAD".into()),
        });
    }

    let env: HashMap<String, String> = std::env::vars().collect();
    let receipt = tofu_project::git_landing_engine::publication::land(project_path, branch, &env)
        .map_err(|e| format!("Landing `{branch}` failed: {e}"))?;
    match receipt["status"].as_str() {
        Some("landed") => {
            let landed_sha = receipt
                .get("commit")
                .or_else(|| receipt.get("landedCommit"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("Landing receipt for `{branch}` missing commit SHA"))?;
            let is_anc = is_git_ancestor(project_path, &tip, "HEAD");
            if !is_anc {
                return Err(format!(
                    "Landing receipt reported landed ({landed_sha}), but `{tip}` is not an ancestor of HEAD"
                ));
            }
            let cleaned = cleanup_subagent_worktree(
                project_path,
                worktree_root,
                branch,
                workspace,
                true,
                false,
            )
            .unwrap_or(false);
            Ok(SubagentLandOutcome {
                landed: true,
                landed_sha: Some(landed_sha),
                cleaned_worktree: cleaned,
                conflict: false,
                conflict_paths: Vec::new(),
                reason: None,
            })
        }
        Some("already-merged") => {
            let is_anc = is_git_ancestor(project_path, &tip, "HEAD");
            if !is_anc {
                return Err(format!(
                    "Landing reported already-merged for `{branch}`, but `{tip}` is not reachable from HEAD"
                ));
            }
            let head = git_cmd_output(project_path, &["rev-parse", "HEAD"])?;
            let cleaned = cleanup_subagent_worktree(
                project_path,
                worktree_root,
                branch,
                workspace,
                true,
                false,
            )
            .unwrap_or(false);
            Ok(SubagentLandOutcome {
                landed: true,
                landed_sha: Some(head),
                cleaned_worktree: cleaned,
                conflict: false,
                conflict_paths: Vec::new(),
                reason: Some("already_merged".into()),
            })
        }
        other => {
            let reason = receipt
                .get("reason")
                .or_else(|| receipt.get("message"))
                .or_else(|| receipt.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| receipt.to_string());
            let conflict_paths: Vec<String> = receipt
                .get("paths")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let reason_lc = reason.to_ascii_lowercase();
            let is_conflict = matches!(other, Some("conflict" | "merge_conflict"))
                || reason_lc.contains("conflict")
                || !conflict_paths.is_empty();
            Ok(SubagentLandOutcome {
                landed: false,
                landed_sha: None,
                cleaned_worktree: false,
                conflict: is_conflict,
                conflict_paths,
                reason: Some(format!("{}: {reason}", other.unwrap_or("refused"))),
            })
        }
    }
}

/// Reclaim a managed Swarm/sub-agent worktree (and optionally delete its branch)
/// using the narrow per-repo admin lock. Refuses dirty worktrees unless `force`.
pub fn cleanup_subagent_worktree(
    project_path: &Path,
    worktree_root: &Path,
    branch: &str,
    workspace: Option<&Path>,
    delete_branch: bool,
    force: bool,
) -> Result<bool, String> {
    if !branch.starts_with("swarm/") {
        return Err(format!("Refusing to clean non-swarm branch `{branch}`"));
    }
    let Some(workspace) = workspace else {
        return Ok(false);
    };
    tofu_project::git_lanes_engine::reclaim_worker_lane(
        project_path,
        worktree_root,
        branch,
        tofu_project::git_lanes_engine::WorkerCleanup::Swarm {
            workspace,
            delete_branch,
            force,
        },
    )
    .map_err(|err| err.to_string())
}

// ── Storage-Optional Sub-Agent Runner ────────────────────────────────────────

struct CountingProviderGuard<'a> {
    inner: &'a dyn ProviderPort,
    rounds_used: &'a AtomicU32,
    model_terminal: &'a AtomicBool,
}

impl ProviderPort for CountingProviderGuard<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        if cancel.is_cancelled() {
            return ProviderOutcome::Cancelled {
                partial_text: String::new(),
            };
        }
        self.rounds_used.fetch_add(1, Ordering::AcqRel);
        let outcome = self.inner.stream(request, on_item, cancel);
        if matches!(outcome, ProviderOutcome::Completed { .. }) {
            self.model_terminal.store(true, Ordering::Release);
        }
        outcome
    }
}

/// Configuration for running a storage-optional sub-agent on the shared
/// [`super::session`] loop (works both standalone without `StorageV2Client` /
/// `ServeContext` and inside `tofu-engine serve`).
pub struct SubagentRunConfig<'a> {
    pub provider: &'a dyn ProviderPort,
    pub redactor: &'a dyn SettlementRedactor,
    pub owner_user_id: u64,
    pub conversation_id: &'a str,
    pub workspace: &'a Path,
    pub read_only_roots: &'a [PathBuf],
    pub data_root: &'a Path,
    pub task_id: &'a str,
    pub model: &'a str,
    pub role: &'a str,
    pub objective: &'a str,
    pub writable: bool,
    pub use_tools: bool,
    pub verification_command: Option<&'a str>,
    pub extra_hooks: Vec<Arc<dyn HarnessHook>>,
    pub storage_client: Option<Arc<StorageV2Client>>,
    pub registry: Option<Arc<ActiveTurnRegistry>>,
    pub child_frame_id: Option<u64>,
    pub cancel: &'a CancelToken,
    pub system_prompt_override: Option<&'a str>,
}

/// Result of one sub-agent execution, including deterministic verification gate
/// status when `verification_command` was supplied.
#[derive(Debug, Clone)]
pub struct SubagentRunOutcome {
    pub status: &'static str,
    pub final_answer: Option<String>,
    pub error_message: Option<String>,
    pub rounds_used: u32,
    pub usage_json: Value,
    pub model_terminal: bool,
    pub verification_passed: Option<bool>,
    pub verification_runs: u32,
    pub verification_command: Option<String>,
    pub verification_error: Option<String>,
}

impl SubagentRunOutcome {
    pub fn to_result_json(&self, model: &str) -> Value {
        let mut obj = Map::new();
        obj.insert("model".into(), json!(model));
        obj.insert("rounds_used".into(), json!(self.rounds_used));
        obj.insert("usage".into(), self.usage_json.clone());
        if let Some(ref ans) = self.final_answer {
            obj.insert("final_answer".into(), json!(ans));
        }
        if let Some(ref err) = self.error_message {
            obj.insert("error_message".into(), json!(err));
        }
        if let Some(ref cmd) = self.verification_command {
            obj.insert("verification_command".into(), json!(cmd));
            obj.insert("verification_runs".into(), json!(self.verification_runs));
        }
        if let Some(passed) = self.verification_passed {
            obj.insert("verification_passed".into(), json!(passed));
        }
        if let Some(ref verr) = self.verification_error {
            obj.insert("verification_error".into(), json!(verr));
        }
        Value::Object(obj)
    }
}

/// Execute a sub-agent on the shared [`super::session::run_with_runtime`] loop.
///
/// When `cfg.verification_command` is `Some(cmd)` (non-empty), attaches a
/// deterministic [`CommandVerificationHook`] implementing
/// [`HarnessHook::before_settle`] so premature completion is vetoed until `cmd`
/// exits `0` inside `cfg.workspace`.
pub fn run_subagent(cfg: SubagentRunConfig<'_>) -> SubagentRunOutcome {
    let rounds_used = AtomicU32::new(0);
    let model_terminal = AtomicBool::new(false);
    let guarded_provider = CountingProviderGuard {
        inner: cfg.provider,
        rounds_used: &rounds_used,
        model_terminal: &model_terminal,
    };

    let allowed_names = if cfg.writable {
        SUBAGENT_ALLOWED_WRITABLE_TOOLS
    } else {
        SUBAGENT_ALLOWED_READ_ONLY_TOOLS
    };
    let wire_names = if cfg.writable {
        SUBAGENT_WIRE_WRITABLE_TOOLS
    } else {
        SUBAGENT_WIRE_READ_ONLY_TOOLS
    };

    let mut tool_port = ProductionToolPort::new(
        cfg.workspace.to_path_buf(),
        cfg.owner_user_id,
        cfg.task_id,
        cfg.registry.clone(),
        None,
    )
    .with_session_role(SessionRole::TaskWorkerL2)
    .with_data_root(cfg.data_root.to_path_buf())
    .with_frame_id(cfg.child_frame_id.unwrap_or(0))
    .with_workspace_roots(Vec::new(), cfg.read_only_roots.to_vec());
    if let Some(ref client) = cfg.storage_client {
        tool_port = tool_port.with_storage(Arc::clone(client), cfg.conversation_id);
    }
    if cfg.writable {
        tool_port = tool_port.with_read_before_edit(true);
    } else {
        tool_port = tool_port.with_dag_read_only();
    }
    tool_port.wire_visible_names = wire_names.iter().map(|s| (*s).to_owned()).collect();
    tool_port
        .tool_schemas
        .retain(|name, _| allowed_names.contains(&name.as_str()));

    let text_port = TextOnlySubagentToolPort;
    let tools_port: &dyn ToolPort = if cfg.use_tools {
        &tool_port
    } else {
        &text_port
    };

    let ledger_port = cfg
        .storage_client
        .as_ref()
        .zip(cfg.child_frame_id)
        .map(|(client, _)| {
            StorageLedgerPort::new(Arc::clone(client), LedgerStorageConfig::default())
        });

    let mut runtime = RuntimeOptions {
        enable_tool_input_repair: cfg.use_tools,
        tool_schemas: cfg.use_tools.then_some(&tool_port.tool_schemas),
        enable_streaming_tool_exec: false,
        emit_round_usage: true,
        ledger: cfg
            .child_frame_id
            .zip(ledger_port.as_ref())
            .map(|(frame_id, port)| LedgerBinding {
                port,
                worker: None,
                conversation_id: cfg.conversation_id.to_owned(),
                frame_id,
                append_initial: true,
                cold_resume: false,
            }),
        omit_trace_history: true,
        conversation_id: cfg.conversation_id.to_owned(),
        ..Default::default()
    };

    if cfg.use_tools {
        runtime = runtime.with_hook(Arc::new(SubagentToolAllowlistHook {
            writable: cfg.writable,
        }));
    }
    for hook in cfg.extra_hooks {
        runtime = runtime.with_hook(hook);
    }

    let verify_cmd = cfg
        .verification_command
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let verify_hook = verify_cmd.map(|cmd| {
        Arc::new(
            CommandVerificationHook::new(cfg.workspace, cmd)
                .with_identity(cfg.owner_user_id, cfg.task_id),
        )
    });
    if let Some(ref hook) = verify_hook {
        runtime = runtime.with_hook(Arc::clone(hook) as Arc<dyn HarnessHook>);
    }

    let session = SessionConfig {
        task_id: cfg.task_id.to_owned(),
        attempt_id: cfg.task_id.to_owned(),
        turn_id: cfg.task_id.to_owned(),
        owner_user_id: cfg.owner_user_id,
        primary_model: cfg.model.to_owned(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };

    let sys_prompt = cfg
        .system_prompt_override
        .map(str::to_owned)
        .unwrap_or_else(|| subagent_system_prompt(cfg.role, cfg.writable, cfg.use_tools));
    let messages = vec![
        Message::text(Role::System, sys_prompt),
        Message::text(Role::User, cfg.objective),
    ];

    let store = EphemeralSubagentStore {
        allow_read_only_tools: cfg.use_tools,
        allow_mutating_tools: cfg.writable,
    };
    let outcome = run_with_runtime(
        &session,
        messages,
        String::new(),
        &Ports {
            provider: &guarded_provider,
            tools: tools_port,
            store: &store,
            sink: &NullEventSink,
            redactor: cfg.redactor,
            pause: &|_| {},
        },
        &runtime,
        cfg.cancel,
    );

    let rounds = rounds_used.load(Ordering::Acquire).max(1);
    let usage_json = outcome.usage_totals.to_projection_json();
    let terminal_ok = model_terminal.load(Ordering::Acquire);
    let verification_runs = verify_hook.as_ref().map_or(0, |h| h.runs());
    let verification_passed = verify_hook.as_ref().map(|h| h.passed());
    let verification_error = verify_hook
        .as_ref()
        .filter(|h| !h.passed())
        .and_then(|h| h.last_outcome())
        .map(|o| CommandVerificationHook::format_failure_feedback(&o));

    match (
        outcome.finish_reason.as_deref(),
        outcome.content.trim().is_empty(),
    ) {
        (Some("stop"), false) => {
            if verification_passed == Some(false) {
                SubagentRunOutcome {
                    status: "failed",
                    final_answer: Some(outcome.content),
                    error_message: Some(verification_error.clone().unwrap_or_else(|| {
                        "Verification command did not exit 0 before settlement".into()
                    })),
                    rounds_used: rounds,
                    usage_json,
                    model_terminal: terminal_ok,
                    verification_passed,
                    verification_runs,
                    verification_command: verify_cmd.map(str::to_owned),
                    verification_error,
                }
            } else {
                SubagentRunOutcome {
                    status: "completed",
                    final_answer: Some(outcome.content),
                    error_message: None,
                    rounds_used: rounds,
                    usage_json,
                    model_terminal: terminal_ok,
                    verification_passed,
                    verification_runs,
                    verification_command: verify_cmd.map(str::to_owned),
                    verification_error: None,
                }
            }
        }
        (Some("aborted"), _) => SubagentRunOutcome {
            status: "cancelled",
            final_answer: None,
            error_message: Some("The Swarm sub-agent was stopped".into()),
            rounds_used: rounds,
            usage_json,
            model_terminal: terminal_ok,
            verification_passed,
            verification_runs,
            verification_command: verify_cmd.map(str::to_owned),
            verification_error,
        },
        _ => SubagentRunOutcome {
            status: "failed",
            final_answer: None,
            error_message: Some(
                outcome
                    .error_detail
                    .unwrap_or_else(|| "The Swarm model did not complete".into()),
            ),
            rounds_used: rounds,
            usage_json,
            model_terminal: terminal_ok,
            verification_passed,
            verification_runs,
            verification_command: verify_cmd.map(str::to_owned),
            verification_error,
        },
    }
}

// ── Conflict-Self-Healing Verified Landing + GreenSpineVerifier ──────────────

fn is_rebase_in_progress(workspace: &Path) -> bool {
    for marker in ["rebase-merge", "rebase-apply"] {
        if let Ok(rel_or_abs) = git_cmd_output(workspace, &["rev-parse", "--git-path", marker]) {
            let p = Path::new(rel_or_abs.trim());
            let full = if p.is_absolute() {
                p.to_path_buf()
            } else {
                workspace.join(p)
            };
            if full.exists() {
                return true;
            }
        }
    }
    false
}

fn unmerged_conflict_files(workspace: &Path) -> Vec<String> {
    git_cmd_output(workspace, &["diff", "--name-only", "--diff-filter=U"])
        .map(|out| {
            out.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn file_contains_conflict_markers(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.lines()
        .any(|line| line.starts_with("<<<<<<<") || line == "=======" || line.starts_with(">>>>>>>"))
}

fn run_git_rebase_continue(workspace: &Path) -> Result<String, String> {
    let mut cmd = build_git_command(
        workspace,
        &[
            "-c",
            "user.name=ToFu Swarm",
            "-c",
            "user.email=swarm@tofu.local",
            "-c",
            "commit.gpgsign=false",
            "rebase",
            "--continue",
        ],
    );
    cmd.env("GIT_EDITOR", "true");
    // Caller discards stdout; do not falsely report a completed rebase as failed on verbose output.
    run_git_command_bounded(
        &mut cmd,
        "git rebase --continue",
        "subagent_runner_git_rebase_continue",
        DEFAULT_DOMAIN_CLI_TIMEOUT,
        subprocess_output_max_bytes(),
        false,
    )
}

/// Deterministic `before_settle` hook enforcing that an in-progress rebase is
/// fully resolved (zero conflict markers, `git rebase --continue` completed)
/// before `CommandVerificationHook` (if configured) runs to verify the rebased
/// branch.
struct RebaseConflictRepairHook {
    workspace: PathBuf,
}

impl HarnessHook for RebaseConflictRepairHook {
    fn before_settle(
        &self,
        _round: u32,
        _final_text: &str,
        cancel: &CancelToken,
    ) -> SettleDecision {
        if cancel.is_cancelled() {
            return SettleDecision::Accept;
        }
        if !is_rebase_in_progress(&self.workspace) {
            return SettleDecision::Accept;
        }
        let unmerged = unmerged_conflict_files(&self.workspace);
        let still_marked: Vec<String> = unmerged
            .iter()
            .filter(|rel| file_contains_conflict_markers(&self.workspace.join(rel)))
            .cloned()
            .collect();
        if !still_marked.is_empty() {
            return SettleDecision::ContinueWithFeedback(format!(
                "[REBASE CONFLICT GATE]\n\
                 Unresolved Git conflict markers remain in: {}.\n\
                 Edit every conflicted file to integrate both sides cleanly without `<<<<<<<` / `=======` / `>>>>>>>` markers, then conclude.",
                still_marked.join(", ")
            ));
        }
        if !unmerged.is_empty() {
            let mut add_args = Vec::with_capacity(unmerged.len() + 2);
            add_args.push("add");
            add_args.push("--");
            for f in &unmerged {
                add_args.push(f.as_str());
            }
            if let Err(err) = git_cmd_output(&self.workspace, &add_args) {
                return SettleDecision::ContinueWithFeedback(format!(
                    "[REBASE CONFLICT GATE]\nFailed to stage resolved conflict files: {err}"
                ));
            }
        }
        if let Err(err) = run_git_rebase_continue(&self.workspace) {
            let next_unmerged = unmerged_conflict_files(&self.workspace);
            let detail = if !next_unmerged.is_empty() {
                format!(
                    "The next commit in the rebase sequence also conflicted in: {}.",
                    next_unmerged.join(", ")
                )
            } else {
                format!("`git rebase --continue` failed: {err}")
            };
            return SettleDecision::ContinueWithFeedback(format!(
                "[REBASE CONFLICT GATE]\n{detail}\nResolve all remaining conflicts so the rebase finishes cleanly."
            ));
        }
        if is_rebase_in_progress(&self.workspace) {
            return SettleDecision::ContinueWithFeedback(
                "[REBASE CONFLICT GATE]\nGit rebase is still in progress. Finish all remaining rebase steps cleanly.".to_owned(),
            );
        }
        SettleDecision::Accept
    }
}

/// Inputs for deterministic verified auto-landing with automatic conflict
/// self-healing (`rebase -> conflict-repair round -> re-verify -> land ->
/// GreenSpineVerifier`).
pub struct VerifiedLandConfig<'a> {
    pub project_path: &'a Path,
    pub worktree_root: &'a Path,
    pub workspace: &'a Path,
    pub branch: &'a str,
    pub agent_id: &'a str,
    pub objective: &'a str,
    pub verification_command: Option<&'a str>,
    pub green_spine: Option<GreenSpineConfig>,
    pub provider: &'a dyn ProviderPort,
    pub redactor: &'a dyn SettlementRedactor,
    pub owner_user_id: u64,
    pub conversation_id: &'a str,
    pub data_root: &'a Path,
    pub task_id: &'a str,
    pub model: &'a str,
    pub storage_client: Option<Arc<StorageV2Client>>,
    pub registry: Option<Arc<ActiveTurnRegistry>>,
    pub cancel: &'a CancelToken,
}

#[derive(Debug, Clone)]
pub struct VerifiedLandReport {
    pub landed: bool,
    pub landed_sha: Option<String>,
    pub cleaned_worktree: bool,
    pub rebased_and_healed: bool,
    pub repair_rounds: u32,
    pub re_verified: bool,
    pub green_spine: Option<GreenSpineReport>,
    pub reason: Option<String>,
}

fn finalize_post_land_green_spine(
    project_path: &Path,
    agent_id: &str,
    landed_sha: String,
    cleaned_worktree: bool,
    rebased_and_healed: bool,
    repair_rounds: u32,
    re_verified: bool,
    explicit_gs: Option<GreenSpineConfig>,
) -> VerifiedLandReport {
    let repo_key = IntegrationRadar::canonical_repo_key(project_path);
    IntegrationRadar::global().clear_actor_in(&repo_key, agent_id);

    let gs_cfg = explicit_gs.or_else(|| load_green_spine_config(project_path));
    if let Some(cfg) = gs_cfg {
        let report =
            verify_and_bisect_green_spine(project_path, std::slice::from_ref(&landed_sha), &cfg);
        let reverted = report.reverted_commit.is_some();
        let passed = report.passed;
        let reason = if reverted {
            Some(format!(
                "GreenSpineVerifier failed and auto-reverted commit {landed_sha}"
            ))
        } else if !passed {
            Some(format!(
                "GreenSpineVerifier reported regression on landed commit {landed_sha}"
            ))
        } else {
            None
        };
        return VerifiedLandReport {
            landed: !reverted,
            landed_sha: (!reverted).then_some(landed_sha),
            cleaned_worktree,
            rebased_and_healed,
            repair_rounds,
            re_verified,
            green_spine: Some(report),
            reason,
        };
    }

    VerifiedLandReport {
        landed: true,
        landed_sha: Some(landed_sha),
        cleaned_worktree,
        rebased_and_healed,
        repair_rounds,
        re_verified,
        green_spine: None,
        reason: None,
    }
}

/// Land a verified worktree branch into `cfg.project_path`.
///
/// Hard invariants:
/// 1. `auto_land` **NEVER** merges unverified commits: if
///    `cfg.verification_command` is set and `verification_passed != Some(true)`,
///    refuses immediately and preserves the worktree.
/// 2. When a merge conflict occurs against newly landed commits on the target
///    branch, executes an automatic **rebase -> conflict-repair round ->
///    re-verify -> land -> `GreenSpineVerifier`** cycle in the isolated
///    worktree instead of abandoning it.
/// 3. Terminates strictly on forward progress of target `HEAD` (never an
///    arbitrary retry cap) and aborts any unfinished rebase cleanly on failure
///    or cancellation.
pub fn land_verified_with_conflict_healing(
    cfg: VerifiedLandConfig<'_>,
    verification_passed: Option<bool>,
) -> VerifiedLandReport {
    let make_failed = |cleaned_worktree: bool,
                       rebased_and_healed: bool,
                       repair_rounds: u32,
                       re_verified: bool,
                       reason: Option<String>| VerifiedLandReport {
        landed: false,
        landed_sha: None,
        cleaned_worktree,
        rebased_and_healed,
        repair_rounds,
        re_verified,
        green_spine: None,
        reason,
    };

    let verify_cmd = cfg
        .verification_command
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if verify_cmd.is_some() && verification_passed != Some(true) {
        return make_failed(
            false,
            false,
            0,
            false,
            Some(
                "Refusing to auto_land unverified commit: verification_command did not exit 0"
                    .to_owned(),
            ),
        );
    }

    let mut last_rebased_target: Option<String> = None;
    let mut rebased_and_healed = false;
    let mut repair_rounds = 0u32;
    let mut re_verified = false;
    let mut heal_attempt = 0u32;

    loop {
        if cfg.cancel.is_cancelled() {
            return make_failed(
                false,
                rebased_and_healed,
                repair_rounds,
                re_verified,
                Some("Cancelled before landing".to_owned()),
            );
        }
        let tip = match git_cmd_output(cfg.workspace, &["rev-parse", "HEAD"]) {
            Ok(sha) => sha,
            Err(err) => {
                return make_failed(
                    false,
                    rebased_and_healed,
                    repair_rounds,
                    re_verified,
                    Some(format!("Failed reading worktree HEAD: {err}")),
                );
            }
        };

        let attempt_res = land_subagent_branch(
            cfg.project_path,
            cfg.worktree_root,
            cfg.branch,
            Some(&tip),
            Some(cfg.workspace),
        );
        let outcome = match attempt_res {
            Ok(o) => o,
            Err(err) => {
                return make_failed(
                    false,
                    rebased_and_healed,
                    repair_rounds,
                    re_verified,
                    Some(err),
                );
            }
        };

        if outcome.landed {
            let landed_sha = outcome.landed_sha.unwrap_or(tip);
            return finalize_post_land_green_spine(
                cfg.project_path,
                cfg.agent_id,
                landed_sha,
                outcome.cleaned_worktree,
                rebased_and_healed,
                repair_rounds,
                re_verified,
                cfg.green_spine,
            );
        }

        if !outcome.conflict {
            return make_failed(
                outcome.cleaned_worktree,
                rebased_and_healed,
                repair_rounds,
                re_verified,
                outcome.reason,
            );
        }

        let target_head = match git_cmd_output(cfg.project_path, &["rev-parse", "HEAD"]) {
            Ok(sha) => sha,
            Err(err) => {
                return make_failed(
                    false,
                    rebased_and_healed,
                    repair_rounds,
                    re_verified,
                    Some(format!("Failed reading target HEAD for rebase: {err}")),
                );
            }
        };
        if last_rebased_target.as_deref() == Some(target_head.as_str()) {
            return make_failed(
                false,
                rebased_and_healed,
                repair_rounds,
                re_verified,
                Some(format!(
                    "Conflict persists even after rebasing onto target HEAD {target_head}: {}",
                    outcome.reason.unwrap_or_default()
                )),
            );
        }
        last_rebased_target = Some(target_head.clone());
        heal_attempt = heal_attempt.saturating_add(1);

        // Start rebase onto newly landed target HEAD inside the isolated worktree.
        let rebase_res = git_cmd_output(
            cfg.workspace,
            &[
                "-c",
                "user.name=ToFu Swarm",
                "-c",
                "user.email=swarm@tofu.local",
                "-c",
                "commit.gpgsign=false",
                "rebase",
                &target_head,
            ],
        );

        enum RebaseRepairNeed {
            MergeConflict,
            PostRebaseVerificationFailed { command: String, feedback: String },
        }

        let repair_need = match rebase_res {
            Ok(_) => {
                // Clean Git rebase! Still deterministically re-verify against
                // `verification_command` before landing (semantic regressions
                // can occur even on a clean textual rebase).
                if let Some(cmd) = verify_cmd {
                    let check = CommandVerificationHook::new(cfg.workspace, cmd)
                        .with_identity(cfg.owner_user_id, cfg.task_id)
                        .run_check(heal_attempt, cfg.cancel);
                    if check.passed {
                        rebased_and_healed = true;
                        re_verified = true;
                        None
                    } else {
                        Some(RebaseRepairNeed::PostRebaseVerificationFailed {
                            command: cmd.to_owned(),
                            feedback: CommandVerificationHook::format_failure_feedback(&check),
                        })
                    }
                } else {
                    rebased_and_healed = true;
                    None
                }
            }
            Err(_) => Some(RebaseRepairNeed::MergeConflict),
        };

        if let Some(repair_need) = repair_need {
            let (repair_objective, repair_task_id, extra_hooks, system_prompt, default_fail_msg) =
                match repair_need {
                    RebaseRepairNeed::MergeConflict => {
                        let conflicted = unmerged_conflict_files(cfg.workspace);
                        let status_short = git_cmd_output(cfg.workspace, &["status", "--short"])
                            .unwrap_or_default();
                        let conflict_list = if !conflicted.is_empty() {
                            conflicted.join(", ")
                        } else if !outcome.conflict_paths.is_empty() {
                            outcome.conflict_paths.join(", ")
                        } else {
                            "(inspect `git status`)".to_owned()
                        };
                        let objective = format!(
                            "Your isolated branch `{}` hit a merge conflict against newly landed commit `{target_head}` on the target branch during auto-land.\n\
                             Original objective: {}\n\
                             Conflicted files: {conflict_list}\n\
                             Git status:\n{status_short}\n\n\
                             Instructions:\n\
                             1. Read each conflicted file, preserve BOTH the newly landed target changes and your original objective cleanly, and remove all conflict markers (`<<<<<<<`, `=======`, `>>>>>>>`).\n\
                             2. Ensure the rebase completes cleanly and all verification checks pass.\n\
                             3. Summarize the conflict resolution concisely once fixed.",
                            cfg.branch, cfg.objective
                        );
                        let hook: Arc<dyn HarnessHook> = Arc::new(RebaseConflictRepairHook {
                            workspace: cfg.workspace.to_path_buf(),
                        });
                        (
                            objective,
                            format!("{}:conflict-heal-{heal_attempt}", cfg.task_id),
                            vec![hook],
                            "You are resolving a Git rebase conflict inside an isolated worktree so both \
                             newly landed sibling changes and your feature coexist cleanly and pass all \
                             verification checks. Never ask the human directly.",
                            "Conflict-repair round did not cleanly finish rebase and verification",
                        )
                    }
                    RebaseRepairNeed::PostRebaseVerificationFailed { command, feedback } => {
                        let objective = format!(
                            "Your isolated branch `{}` rebased cleanly onto newly landed commit `{target_head}` with ZERO merge conflicts, \
                             but post-rebase verification (`{command}`) failed.\n\
                             Original objective: {}\n\n\
                             {feedback}\n\n\
                             Instructions:\n\
                             1. Fix the semantic/integration regression introduced by combining your changes with `{target_head}` while preserving both.\n\
                             2. Re-run `{command}` and ensure all verification checks pass.\n\
                             3. Summarize the verification fix concisely once green.",
                            cfg.branch, cfg.objective
                        );
                        (
                            objective,
                            format!("{}:verify-heal-{heal_attempt}", cfg.task_id),
                            Vec::new(),
                            "Your Git rebase onto the target branch succeeded cleanly, and you are now \
                             fixing a post-rebase verification failure inside an isolated worktree so both \
                             newly landed sibling changes and your feature pass all verification checks. \
                             Never ask the human directly.",
                            "Post-rebase verification repair round did not pass verification",
                        )
                    }
                };
            let repair_outcome = run_subagent(SubagentRunConfig {
                provider: cfg.provider,
                redactor: cfg.redactor,
                owner_user_id: cfg.owner_user_id,
                conversation_id: cfg.conversation_id,
                workspace: cfg.workspace,
                read_only_roots: &[],
                data_root: cfg.data_root,
                task_id: &repair_task_id,
                model: cfg.model,
                role: "coder",
                objective: &repair_objective,
                writable: true,
                use_tools: true,
                verification_command: verify_cmd,
                extra_hooks,
                storage_client: cfg.storage_client.clone(),
                registry: cfg.registry.clone(),
                child_frame_id: None,
                cancel: cfg.cancel,
                system_prompt_override: Some(system_prompt),
            });
            repair_rounds = repair_rounds.saturating_add(repair_outcome.rounds_used);

            let rebase_still_active = is_rebase_in_progress(cfg.workspace);
            let repair_verified =
                verify_cmd.is_none() || repair_outcome.verification_passed == Some(true);
            if repair_outcome.status != "completed" || rebase_still_active || !repair_verified {
                if rebase_still_active {
                    let _ = git_cmd_output(cfg.workspace, &["rebase", "--abort"]);
                }
                return make_failed(
                    false,
                    false,
                    repair_rounds,
                    false,
                    Some(
                        repair_outcome
                            .error_message
                            .or(repair_outcome.verification_error)
                            .unwrap_or_else(|| default_fail_msg.to_owned()),
                    ),
                );
            }

            if let Err(err) = auto_checkpoint_worktree(cfg.workspace, cfg.agent_id) {
                return make_failed(
                    false,
                    false,
                    repair_rounds,
                    false,
                    Some(format!("Failed checkpointing conflict-repair edits: {err}")),
                );
            }
            rebased_and_healed = true;
            if verify_cmd.is_some() {
                re_verified = true;
            }
        }
    }
}

#[cfg(test)]
#[path = "subagent_runner_tests.rs"]
mod tests;
